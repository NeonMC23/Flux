# Changelog

All notable changes to Flux are documented here. Flux uses semantic versioning
for release artifacts while the workspace remains at `0.1.0` until the first
authorized release.

## Unreleased — M35 motion system completion and experience refinement

### Shared transforms and choreography

- Added `motion_transform`, a reusable Iced widget wrapping
  `renderer.with_transformation` with centre-based scale/translate, identity
  fast path and inverse pointer mapping for correct hover/click hit-testing.
- Central page rise now uses the shared transform with stable layout.
- Cards (Home media cards, Artist/Album/Track grids, Smart Collections) and
  list rows (Tracks and grouped Artist/Album/Folder lists) enter with a
  bounded stagger derived from page progress, without per-item timers or
  layout reflow.

### Visualizers and Living Field

- Visualizer mode changes now crossfade: the outgoing and incoming renderers
  draw together over one shared panel surface with split opacity, retarget on
  rapid switches and clear the outgoing renderer once settled.
- The Living Field adds a travelling elliptical energy front that carries
  peak highlights and warmth through the deterministic 112 × 12 grid while
  keeping idle calm and the same Home-only 80 ms timer.
- Reduce Motion snaps visualizer changes, clears outgoing state and removes
  the player visualizer immediately.

### Dialogs, contextual panels and navigation polish

- Wrapped remaining dialogs (batch review, album transfer, deletion, Import
  overlay, Import Artist/Album editors) in the shared lift/scale transform
  over a fixed backdrop.
- Import stage changes, Settings appearance updates, queue overlay, lyrics
  overlay and anchored Track menu now use shared transforms instead of
  layout-changing padding/offset hacks.
- Navigation resets the top-level page scroll to the top while preserving
  nested dialog/panel scroll state.
- Added motion tests for transform composition, stagger bounds, crossfade
  opacity split, interruption, settling/timer shutdown and reduced-motion
  snapping; recorded normal/narrow-width evidence and updated motion docs.

## Unreleased — M34 motion design and animation

### Motion system

- Added a shared, interruption-safe `MotionValue` scalar transition with
  fast/standard/emphasis durations and OutCubic/OutQuint easing.
- Navigation changes now use one central signature: the page rises 10 px and
  settles over 320 ms while the active sidebar destination fades its tint,
  border, text and 2 px indicator over 190 ms.
- The 16 ms motion timer exists only while an animation is active. Reduced
  Motion resolves spatial transitions immediately and disables favourite
  pulses and ambient drift.

### Player and visualizers

- Track changes pulse the player artwork border and settle its identity block
  by 6 px without changing the transport layout.
- Play/pause/stop state changes draw a short accent halo around the transport
  controls.
- Favourite toggles run a bounded 140 ms pulse on the matching Track.
- Wave, Ambient Orbs and Pixel Wave reveal over 190 ms rather than hard-cutting
  when the mode changes.

### Dialogs and import

- Playlist, lyrics-import and Import entity dialogs lift into place over
  190 ms.
- Import stage changes lift the workspace by 8 px while preserving every
  existing source, review and validation behavior.

### Living Field and cards

- Idle/playing energy now blends through a separate atmosphere energy value so
  pause/stop no longer collapse the field abruptly.
- Shared cards gain a subtle hover shadow and accent-tinted pressed state while
  keeping instant hover/press colour feedback.

### Documentation

- Added `docs/m34-motion-system.md` with references, timing/easing categories,
  architecture, reduced-motion behavior and limitations.

## Unreleased — M33 visual identity and interaction overhaul

### Colour and theme

- Corrected the CachyOS colour shift by preferring the GL renderer on Linux
  Wayland; the Vulkan surface double-encoded sRGB and lifted every dark token.
  `WGPU_BACKEND` and `FLUX_RENDERER` remain explicit overrides.
- Derived button hover/pressed shades, transport and slider active states from
  the active accent. Removed fixed Flux Pink from accent interaction states.
- Placeholder artwork/initial tiles now mix the active accent with neutral
  targets instead of using a fixed pink/violet palette.
- Verified Amber across buttons, navigation, progress, transport and sliders.

### Cards, lists and favourites

- Added shared card variants with fixed heights, shared radius/padding,
  full-surface hover, clipped one-line text and reserved footer alignment.
- Artist and Album cards are now fully clickable; Play moved to detail pages.
- Dashboard media cards and sections have consistent dimensions and no text
  bleed into adjacent cards; ranked rows and smart-collection previews are
  clipped, and the continue card no longer changes the hero height.
- Track list selection is a tinted surface instead of a harsh full outline.
- Added a solid filled favourite heart tinted by the active accent.
- Search result text, Smart Collection previews/counts and Artist discography
  metadata are clipped/pluralized for narrow layouts.

### Import

- Replaced the mixed Artist/Album creation controls with a search field, direct
  result rows and a compact adjacent `+`.
- Artist and Album creation now open centred modal dialogs over the review.
- Creation pre-fills from the current search/proposal; Cancel preserves the
  selection and draft; image Clear no longer cancels the editor.

### Audio Atmosphere

- Replaced the reused Home visualizer with an original Living Field environment:
  bounded deterministic cells, organic ribbons, depth layers, cool/warm accent
  mixing, energy/low/high/peak response and idle ambient drift.
- Added a separate 80 ms atmosphere phase, pause/stop behaviour and Reduced
  Motion stillness. Rendering remains outside the audio callback and allocates
  no particles at runtime.

### Documentation

- Added `docs/m33-visual-overhaul.md` with the audit matrix, design rules,
  Living Field architecture and remaining validation.

## Unreleased — M32 visual identity and renderer correction

### Rendering and colour

- Investigated the CachyOS “lighter/paler/pink” appearance and proved it was a
  Vulkan Wayland surface colour-space mismatch, not theme persistence or an OS
  appearance setting. Dark tokens (`#0c0a10`) were captured as `#3c3646` and
  `#ff66cc` as `#ffa9e7`, matching a second sRGB encoding.
- On Linux Wayland the GUI now starts with the GL backend unless `WGPU_BACKEND`
  or `FLUX_RENDERER` explicitly requests another backend. GL reproduces every
  token and artwork colour exactly. See `docs/m32-renderer-color-investigation.md`.

## Unreleased — M32 crash-safe import draft recovery

### Import reliability

- Added a versioned per-library import journal storing accumulated sources,
  reviewed metadata, stable Artist/Album decisions, credits, participants,
  artwork and lyrics attachments, duplicate decisions and bulk checks.
- The Import Source step now offers **Restore draft** / **Discard** after a
  crash or restart. Restoring re-runs analysis and the existing preflight; it
  never copies audio or publishes a catalogue batch by itself.
- Journals are atomic, bounded, user-private (`0700`/`0600` on Unix), expire
  after seven days (expired journals for every library are swept when Import
  opens), and contain no audio contents.
- Recovery applies only fields that differ, so untouched metadata keeps its
  original filename/folder provenance instead of appearing manually edited.
- Missing sources and attachments are reported without failing recovery.
- A clean or partial publication, Reset and Cancel remove the journal; an
  all-failed commit keeps it for retry. Completed journals are never recreated
  by a later UI tick.
- Corrupt, newer and wrong-library journals are reported and preserved.

### Artwork

- Added a bounded, read-only embedded-picture fallback after managed Track,
  Album and Artist inheritance. Album fallback uses the first playable Track in
  canonical order; Artist fallback uses the first associated Album's first
  Track; standalone Tracks use their own file.
- Embedded extraction and decoding run on the artwork worker with the existing
  512 MiB container, 16 MiB payload, PNG/JPEG/WebP, 4096 px and 16 MP bounds.
  Empty containers are negative-cached without an error badge.
- The cache key includes the audio path, modification time and length, so
  audio replacement invalidates the picture. Embedded artwork is never copied
  into the catalogue or written back to audio tags.
- Album detail reports `embedded` instead of `fallback` when the displayed
  picture came from the audio container.

### Documentation

- Added `docs/m32-import-draft-recovery.md` with the journal model, save/clear
  semantics, corruption handling, tests and known limitations.
- Added `docs/m32-embedded-artwork-fallback.md` with the resolution order,
  bounds, caching, tests and limitations.

## Unreleased — M31 import reliability, personalization and audio-reactive UI

### Import reliability

- Fixed the critical lost-import defect: Artist/Album creation during Organize
  advanced the canonical generation while the reviewed batch retained the old
  generation, so Flux rejected its own prepared work as stale.
- Import-time entity/artwork mutations now refresh the reviewed generation.
- Added structured preflight validation for library identity, destination
  Album snapshots, sources, Artists, credits, participants, artwork and
  ambiguous Album titles.
- Failed validation/preparation/commit retains the complete draft and offers
  Back to Organize, Retry Import, Discard draft or Close. Metadata edits, source
  selections and decisions are preserved.
- Added a deterministic failure/retry regression.

### Multi-source import

- Source selection accumulates folders/files from native pickers, Flux Browser,
  drag-and-drop and manual paths instead of auto-starting analysis.
- Added selected-source list, per-source removal, Clear all and explicit
  Analyze.
- Duplicate sources and overlapping parent/child folder selections are skipped
  without duplicate Track discovery.

### Organization UX

- Artist and Album selectors show their selected entities, support filtering and
  searchable stable-ID selection, and use shared Flux select styling.
- Album creation retains owner, participants, release type and artwork; Album
  assignment skips Tracks with a different physical owner with a clear warning.
- Pick lists no longer retain misleading placeholders after selection.

### Theme and personalization

- Added centralized runtime surface/text/border tokens used by the shell,
  cards, menus, queue, import and player.
- Added Flux, Midnight, Slate and Wine surface presets.
- Added persisted custom `#rrggbb` accent with contrast rejection and migration
  from curated accents.
- Added persisted Wave, Ambient Orbs and Pixel Wave visualizer modes.

### Audio-reactive UI

- Derived smoothed RMS, peak, low/high estimates and phase from the existing
  bounded waveform tap without touching the real-time callback.
- Added Ambient Orbs and Pixel Wave renderers using supported renderer
  primitives.
- Added a Home Audio Atmosphere card plus selected visualizer in the player.
- Pause freezes the visualization; stop/silence resets it; Reduce Motion hides
  it.

### Playlists and presentation

- Playlist collection now uses artwork-composition cards with count, duration
  and direct Play.
- Playlist detail shows composition and total duration; rows show artwork.
- Numeric durations use monospace; cards and list/grid controls remain coherent
  across themed surfaces.

### Documentation

- Added `docs/m31-transformation.md` with the import root cause, guarantees,
  theme/visualizer architecture and limitations.

## Unreleased — M30 product transformation

### Library lifecycle

- Moved canonical creation leases into a per-user cache lock directory, so no
  technical `.flux-create.lock` file is left beside the user's music library.
  Cross-process exclusion and crash release are preserved.
- Added active-library availability detection. A deleted/unmounted library
  stops presentation and opens setup instead of showing stale catalogue data as
  writable.

### Artwork inheritance

- Added deterministic effective artwork: explicit Track → Album → fallback;
  explicit Album → first suitable Track in Album order → owner/participant
  portrait; explicit Artist → stable associated Album artwork.
- Effective paths drive GUI caching and invalidate naturally on artwork,
  membership and ordering changes. Editors show the effective source.

### Import

- Redesigned Import as a full native workspace with no popup close control,
  popup border, dead right margin or fixed popup height.
- Replaced primary free-text Artist association with searchable stable-ID
  selection and an immediate Create Artist surface (name, portrait, validation,
  duplicate rejection).
- Added an immediate Create Album surface with owner, release type, participants
  and artwork. New entities are reusable in the same import session.
- Added visible bulk organization, progressive artwork/lyrics disclosure,
  clear **No Album** semantics and deterministic collaborative Album
  duplicate prevention.

### Catalogue and interaction

- Fixed global shortcuts stealing input from focused text fields at the shared
  event-routing layer.
- Rebuilt the Tracks toolbar into one aligned row with a fixed-width search
  field and a separate active-filter row.
- Added proper List and Grid icons, wider Track cards, larger artwork,
  single-line truncation, distinct row states and shared Artist/Album Track
  rows.
- Replaced catalogue/queue/playlist pagination with continuous incremental
  loading and quiet progress footers.

### Playback and queue

- Crossfade now keeps the outgoing Track foregrounded and its progress moving
  until the overlap has fully finished; the incoming Track then takes over with
  its actual already-played position.
- Paused oscilloscope freezes in place; Reduce Motion removes the visualizer
  area; silent/stopped playback no longer draws an idle glowing bar.
- Clear Queue now clears pending entries while preserving active playback and
  the active QueueEntryId; stopped/unloaded selections clear normally.

### Settings and visual polish

- Custom display scale from 80% to 140%, with slider preview, commit and
  persistence.
- Setup moved into the sidebar between Import Music and Settings.
- Improved filter chips, scrollbar contrast, card geometry, queue width,
  import layout and idle player composition.

## Unreleased — M29 product redesign and reliability

### Critical playback fixes

- Artwork now loads automatically for visible Track rows, Home shelves, the
  queue page, Artist profile cards and Album relations. Requests are bounded,
  cache-aware, progressively filled and invalidated by cover content changes.
- Fixed incoming Track position after seeking near the end and allowing a
  crossfade: the engine now sums the seek baseline and delivered frames before
  subtracting the source start, so the active Track's progress starts at zero
  and follows its own decoder. Gapless handoffs and repeated seeks are covered
  by deterministic engine and Controller tests.

### Interaction and workflow

- Added persisted Tracks/Artists/Albums list and grid modes.
- Redesigned the Tracks toolbar around search, filters, sorting and view mode.
  Added an artwork-forward Track grid and distinct row hover/selection/focus/
  playing states.
- Redesigned Settings as a centered, width-capped two-column composition with
  keycap-based shortcut groups.
- Added native folder selection for the library location.
- Replaced the expanded audio-device list with a compact collapsible selector;
  explicit selection, unavailable devices and recovery reporting are preserved.
- Split the import workflow into Source, Analyze, Organize, Review and Import
  steps with preserved state and safe cancellation.
- Hosted Import Music in a real secondary native window using `iced::daemon`,
  with per-window input routing and shared Controller state.
- Added Artist profile cards, Album discography cards, Smart Collection cards,
  responsive Home shelves and an accent-aware in-app logo.
- Anchored Track action menus to the invoking row, fitted them to their
  contents, and added restrained menu/queue transitions that respect Reduce
  motion.

### Documentation

- Added `docs/m29-product-redesign.md` covering artwork loading, crossfade
  position semantics, view modes, import architecture, the native window and
  platform limitations.

## [0.1.0] — 2026-11-21

### M28 product consistency and playback reliability

- Completed a playback lifecycle audit covering explicit/default device
  selection, startup unavailability, stream loss, bounded recovery, pause/stop
  intent, output switching, queue identity and shutdown. No concrete engine
  defect was found, so the real audio path was left unchanged.
- Fixed a GUI/TUI consistency defect: TUI Track and Queue rows now use the same
  technical-duration fallback as the GUI for older catalogues, including the
  timeline total.
- Fixed a GUI/TUI consistency defect: the TUI now reports `no audio backend`,
  `audio unavailable` or `audio recovering` instead of implying audible output
  from playback intent alone.
- TUI now honors the shared reduced-motion preference and exposes a **Reduce
  motion** Settings row, keeping visualizer behavior consistent with the GUI.
- Added regression coverage for TUI audio-state reporting and reduced-motion
  toggling.
- Documented the playback audit, coverage and remaining hardware validation in
  `docs/m28-product-consistency.md`.

### M27 interaction quality, accessibility and GUI/TUI parity

- Reworked GUI Tab behavior: Tab/Shift+Tab traverse focusable form controls;
  Ctrl+Tab/Shift+Ctrl+Tab cycle primary destinations. Visible focus styling and
  view-switch suppression inside editors are preserved.
- Added keyboard navigation to the queue overlay (select, play, remove, close)
  and to the Track action menu (up/down, Enter, Escape, visible selection).
- Added `M` to open Track actions for the focused/current Track.
- Added a persisted Reduce motion preference in Settings → Appearance; it
  freezes the continuously moving waveform while leaving playback unchanged.
- Implemented TUI import-review Album participant selection with `p`, `a`, `r`,
  existing-Artist disambiguation, owner separation, cancellation and import
  publication tests at 120x36, 80x24 and 40x12.
- Strengthened native identity tests for all canonical PNG sizes, ICO/ICNS
  headers, desktop identity fields and AppStream metadata.
- Documented keyboard behavior, accessibility limits, reduced motion, TUI
  participant workflow and remaining native validation in
  `docs/m27-interaction-accessibility.md`.

### M26 visual polish, playback stability and identity

- Raised the GUI reading scale across titles, rows, metadata, dialogs and
  controls. Added a persisted 100/110/120% text-scale setting in Appearance.
- Added five curated accent presets (Flux Pink default) persisted in shared
  settings and applied to selection, controls, sliders, scrollbars, queue and the
  visualizer.
- Added the canonical Flux mark to the sidebar and a local desktop-identity
  installer for development builds. Existing Linux/Windows/macOS packaging
  resources remain intact.
- Tracks now show inherited Album artwork thumbnails and durations. Missing
  artwork uses a neutral icon placeholder; missing audio remains a separate red
  state.
- Canonical imports persist technical duration. Older records lazily probe and
  cache duration without catalogue writes.
- Fixed player height jumps by reserving fixed progress-row geometry and
  truncating Track metadata to one line.
- Made TITLE, ALBUM, RATE and TIME column headers sortable with direction
  indicators; the advanced sort picker remains at the far right.
- Redesigned the Track context menu with artwork, icons, grouping, readable
  rating labels and explicit disabled states.
- Styled scrollbars as quiet neutral scrollers and added content insets so they
  cannot cover row actions. Settings is now scrollable.
- Preserved the waveform modes and curves; trace colours now follow the accent.
- Documented typography, scale, theme, identity, sorting, scrollbar and remaining
  motion limits in `docs/m26-visual-polish.md`.

### M25 player experience, icons and entity workflows

- Moved Import music from a primary sidebar button to a subdued action above
  Settings. Queue and Lyrics now open from compact player controls; Queue keeps
  stable entry identity, inline/overlay behavior and isolation.
- Added a contextual Lyrics player panel with current-line highlighting, full
  lyrics and editing entry points, without duplicating the playback timeline.
- Replaced GUI Unicode glyphs with a vendored Lucide SVG icon set (ISC license),
  compiled into the binary and used for navigation, transport, rows, actions and
  all Smart Collections. No runtime network access.
- Reworked Track editing: stable-ID primary-Artist selector with inline Artist
  creation; Artist-filtered Album selector including participating Albums and
  inline Album creation; reviewed Album move with save protection.
- Made Artist and Album pages detail-first. Metadata and relationship editors
  sit behind Edit details. Added a compact responsive Artist discography with
  artwork cards, separate owned/participating/credited Album groups, and Album
  play controls.
- Added ID3 APIC and MP4/M4A `covr` extraction tests alongside FLAC/Vorbis.
  Same-Album embedded artwork suggestions now resolve to one deterministic
  cover candidate. Added Album-artwork inheritance and independent Track
  override/replacement/removal coverage.
- Hid Folder navigation for canonical and portable libraries, where it exposed
  internal per-Album `tracks` folders; legacy source-path libraries keep it.
  Restyled Tracks filters as a compact toolbar rather than a permanent card.
- Improved the lyrics editor into readable per-line cards while preserving
  timestamps, Unicode, blank lines and karaoke conversion warnings.
- Documented the M25 product changes and remaining accessibility/native
  validation limits in `docs/m25-player-experience.md`.

### M24 workflow hardening and accessibility foundations

- Import review now distinguishes same managed file, same managed audio,
  duplicate-in-batch, metadata-only match, title collision, probable duplicate
  and ambiguous match. Exact duplicates default to Skip; explicit Update details
  is required for metadata/artwork repair and no duplicate Track is created by
  re-review.
- Import completion reports complete/partial/no-commit outcomes, identifies
  failed reviewed Tracks and explains that failed files were not partially
  catalogue-registered. Cancellation and atomic publication behavior are
  unchanged.
- GUI Track actions were moved from a clipped narrow pick list to a frozen-base
  modal action sheet with full labels, Track context, Escape dismissal and only
  working actions. Queue rows now play by stable QueueEntryId; drag and remove
  are separate labelled controls.
- The queue overlay now uses frozen covered-layer composition; closing it
  restores Search focus. Empty-queue guidance no longer references removed "+"
  row buttons.
- Collaborative Album participant removal in the GUI is now two-step and
  consequence-aware. Same-name Artists are disambiguated in GUI labels and TUI
  Artist rows/detail/owner/participant pickers.
- Added GUI keyboard navigation: Tab/Shift+Tab destinations, ↑/↓ Track focus,
  Enter play, E edit, Y lyrics, A queue, F favorite, I import. Current playback
  and keyboard focus now use distinct markers. Global shortcuts are blocked
  while editors, setup and modal workflows own input.
- TUI import review uses precise duplicate qualifiers and documents `u` for
  explicit update of a unique exact-audio duplicate; compact help is used below
  80 columns.
- Added regression coverage for duplicate status precision, idempotent
  duplicate review, partial import outcome labels, queue entry activation,
  participant confirmation, same-name Artist disambiguation, keyboard
  navigation/focus and input suppression in editors.
- Documented the audit, fixes and remaining accessibility limits in
  `docs/m24-interaction-hardening.md`.

### M23 product UX/UI redesign

- Added a shared product design language (`docs/design-system.md`) covering
  color roles, typography, spacing, surfaces, navigation, selection/focus, one
  playback timeline, context actions and GUI/TUI responsive rules.
- GUI shell redesigned around a Home-first sidebar with Library and Collections
  groups, adaptive 232/204/184 px navigation widths and a single Import action.
  Home is now the default destination.
- Home rebuilt around a library overview, real continue-listening context,
  recent artwork shelves, Top Artists/Albums and metadata/artwork coverage. No
  listening data is invented.
- Artist and Album index rows now use managed artwork with deterministic
  fallbacks. Artist/Album details gained hero surfaces, clearer relationship
  labels, participant presentation and responsive actions.
- Track lists now hide secondary columns and favorite actions before compressing
  primary text, retain one overflow menu, and preserve selected/current/focused
  states. Fixed-order detail views no longer show irrelevant filter controls.
- Inline queue now appears only at genuinely wide window sizes; narrower windows
  use the queue overlay so content does not become cramped. Player and page
  compact thresholds are independent of queue placement.
- TUI gained a Home destination with the shared Recently Played, Recently
  Added, Most Played, Favorites and Highly Rated collections (`F1`–`F8`), plus
  explicit-size rendering tests and evidence at 120×36, 92×24, 80×24 and 40×12.
  Duplicated now-playing metadata was removed: the sidebar rail defers to the
  content side panel when that panel is present, playback time appears only on
  the primary timeline, and redundant sidebar playback details were removed.
- Added responsive GUI/TUI regression tests for shell widths, Home rendering and
  required terminal dimensions.

### M22 canonical multi-artist Albums and schema migration

- Canonical schema 2 adds an explicit, ordered, many-to-many Album participant
  set while retaining `owner_artist_id` strictly as the physical directory and
  Track-owner role. Participation is independent of Track credits in both
  directions, and participant-less Albums remain valid.
- Schema 1 libraries upgrade atomically on open: every physical owner becomes
  the initial participant, all version-1 entity files are rewritten as schema 2
  with unknown JSON fields preserved, and the normal catalogue backup and C1
  journal provide rollback/roll-forward. Malformed schema-2 participant lists
  and unsupported versions fail closed.
- Artist pages now distinguish physical ownership, explicit Album participation
  and Track-credit-only reachability. Album pages list and navigate every
  participant and support searchable add/remove without touching tracks, audio,
  artwork or credits.
- Import review supports collaborative Albums: existing participants are
  preserved, additional participants can be added, and selecting a participant-
  owned Album changes only the physical Track owner while keeping the selected
  Artist credited. Album selection is now filterable.
- Artist deletion no longer cascades shared Albums: participant-only Artists are
  removed from associations without deleting releases, owned shared Albums
  require ownership transfer first, and owned Albums require explicit deletion
  confirmation. Resource cleanup remains post-commit and reference-safe.
- TUI Album detail exposes `Alt+p` participant navigation/editing with explicit
  removal confirmation, and Artist views include participating Albums.
- Added migration fixtures/tests for empty libraries, duplicate Artist names,
  collaborative credits, empty participant sets, interrupted/committed
  migration recovery, unknown-field preservation, participant editing, import
  into collaborative Albums, shared-Album deletion safety and GUI/TUI workflows.

### M21 product redesign and library trust

- Embedded artwork is now extracted read-only as a bounded import suggestion
  (PNG/JPEG/WebP, 16 MiB, 4096 px / 16 MP), never as canonical metadata and
  never written back to audio. Explicit sidecar/manual artwork always wins.
- Existing duplicate reviews retain artwork repair suggestions; they apply only
  through an explicit **Update details** decision, and **Skip** preserves the
  existing Track, metadata and artwork.
- Import review offers a primary existing-Album picker scoped to the chosen
  Artist, shows provenance, artwork readiness and duplicate **Open album/artist**
  actions, and disambiguates same-named Artists by stable ID.
- GUI redesign foundation: icon-led navigation, a restrained accent hierarchy,
  now-playing sidebar block, contextual Lyrics access moved out of the top bar,
  compact collapsible filters with active-state summary, Track overflow menus,
  and a frozen covered layer so hover cannot bleed through modals.
- Dashboard now derives Top Artists, Top Albums, metadata/artwork coverage and
  recent activity from real local plays and library state; no history is
  fabricated.
- TUI composition redesign: persistent destination sidebar on wide terminals,
  adaptive fallback to tabs, one primary playback timeline, a larger real
  visualizer, and balanced now-playing/queue context.
- Documented the Artist/Album/collaboration decision, including the rejected
  duplication model and the migration plan required before any explicit
  multi-artist Album schema.
- Added regressions for duplicate Artist identities, collaborative Album
  reachability, bounded embedded artwork, duplicate artwork repair, entity
  picker disambiguation, Track menus, collapsible filters, hover isolation,
  responsive sidebar thresholds and the single TUI timeline.

### M20.1 CI artifact verification

- Dispatched private packaging runs on the M20 source and, after documentation
  updates, on final candidate `2cb94ab`; downloaded the actual Linux, Windows
  and macOS workflow artifacts from run `44904831642`.
- Verified every published SHA-256 checksum and inspected payload identity,
  version, architecture, resources and signing state.
- Installed, upgraded/reinstalled and removed the actual x86_64 CI `.deb` and
  `.rpm` in disposable Ubuntu 24.04 and Fedora 44 containers, confirming
  glibc 2.39 compatibility and user-data sentinel preservation.
- Confirmed CI-native Windows installer/portable lifecycle and macOS first-run,
  ZIP/DMG mount and ad-hoc signature state.
- Added an exact Windows Authenticode and macOS Developer ID/notarization
  procedure in `docs/signing-and-notarization.md`.

### M20 release-candidate consolidation

- Added a glibc compatibility guard to Linux packaging. Host-local packages that
  exceed the supported Ubuntu 24.04 baseline are refused unless the explicit
  diagnostic override is set, preventing accidentally published incompatible
  `.deb`/`.rpm` artifacts.
- Rebuilt and validated portable, Debian and RPM payloads, first-run GUI startup,
  upgrade/reinstall sentinel preservation, removal behavior and checksums on the
  Linux audit host.
- Regenerated third-party notices and aligned AppStream/RPM release metadata and
  README status with the release-candidate state.
- Consolidated release-readiness evidence, host-package limitations and deferred
  native/manual validation in `docs/release-readiness.md`. Release TUI/GUI
  startup, first-run library creation, package extraction, upgrade sentinels,
  removal behavior and checksums were revalidated locally.

### M19 completion

- TUI Artist deletion transfer now uses explicit destination selection: choose a
  surviving owner, then an eligible existing album or a uniquely titled new
  album and release type. Auto-resolution remains a separate convenience action.
- TUI Album ownership transfer is available from Album detail with `Alt+t`,
  including per-track destination-credit decisions and readiness validation.
- Added regression coverage for interactive artist transfer and album transfer
  with credit resolution.
- Added `docs/release-readiness.md` with release blockers, signing state,
  deferred manual validation and verified packaging inputs.

### M18 completion

- TUI populated-artist deletion now reviews owned and credited tracks through the
  shared `ArtistDeletionPlan`: transfer to a surviving owner, remove a credit,
  explicitly delete twice, reset, or auto-resolve safe decisions. Publication is
  refused until the plan is ready.
- TUI import review supports fixed-target existing albums (`F`) and bulk release
  types (`1`–`5`) while preserving the review-first canonical transaction.
- The TUI was split into `render`, `import`, `forms`, `help`, `text` and
  `visualizer` modules, reducing `main.rs` by roughly a quarter without moving
  domain rules out of `flux-app`.
- Regression tests cover populated-artist transfer deletion, fixed-target import
  and bulk release type application.

### Feature completion

- TUI album order and membership now use shared reviewed plans: `Ctrl+↑/↓`
  reorders canonical album tracks, `Alt+m` moves a track to an owner album or
  standalone state, and stale plans remain rejected.
- TUI safe deletion covers tracks, empty albums and track-free artists with
  explicit confirmation and shared generation/session checks. Placement,
  ratings, lyrics, artwork, queue, history and managed-resource cleanup follow
  the existing canonical deletion semantics.
- TUI managed-audio replacement/repair (`Alt+r`), lyrics export, and import
  review attachment of album artwork, track artwork and lyrics close the main
  terminal feature gaps. Typed paths replace the old `track-id|path` forms for
  artwork, lyrics and replacement.
- GUI queue clearing now exposes a confirmed "Clear queue" action backed by the
  shared Controller operation.
- The TUI renderer's pure text/width helpers and waveform visualizer were split
  into `text` and `visualizer` modules; canonical business logic remains in
  `flux-app`.
- Documentation and the parity matrix were reconciled with the implemented
  workflows and remaining GUI-only review operations.

### Terminal player

- The TUI is now a complete keyboard-first player: Tracks, Artists, Albums,
  Playlists, Collections, Lyrics and Settings destinations; artist and album
  detail navigation; structured prefilled metadata forms; playlist create,
  rename, delete, entry add/remove/reorder and playback; ratings, favorites,
  history collections and audio-device selection.
- Five persisted layouts (Standard, Library, Player, Visualizer, Compact), a
  command palette, contextual help and an explicit queue with follow, jump and
  confirmed clear.
- A real audio visualizer with Waveform, Bars and Pulse modes, shared
  `WaveformScope` processing and the engine's post-gain waveform tap. Hidden
  visualizers stop sampling.
- The GUI and TUI now share smart-collection queries and queue clearing through
  `flux-app::Controller`; neither frontend duplicates domain rules.
- PTY captures and automated tests cover navigation, forms, queue confirmation,
  playlist state, visualization data mapping, preference persistence and a
  5,000-track performance fixture.

### Usability

- The ordinary import now follows Source → Destination → Verify → Import. The
  review leads with title, artist, album, artwork, lyrics and a concise status;
  track/disc numbers, credits, existing Album selection, release metadata,
  bulk actions, direct paths and detailed duplicate handling live under one
  collapsed **Advanced Options** section.
- The sidebar was reduced to primary library destinations, a small Browse group
  (including Folders, Lyrics, Smart Collections and Dashboard) and Settings. Counters, shortcut reminders, technical library identity and
  duplicate setup actions were removed.
- Setup now centers on the active library and audio output, with first-run text
  and advanced Artist/Health/Migration tools collapsed. Library filters are
  collapsed behind **Filters**, and the Track editor leads with title, artist,
  album, artwork and lyrics while ownership, credits, replacement, membership
  and deletion controls are under **Advanced Options**.
- TUI headers and import wording were simplified without changing shared
  Controller behavior or persistence.

### Local library

- Canonical self-contained libraries with stable artist, album, track, playlist
  and queue identities, transactional publication and startup cleanup recovery.
- Artist, Album and Track editing, aliases, descriptions, ownership/credits,
  optional Album membership, standalone Tracks, empty Albums and playlists.
- Managed Artist images, Album covers and per-Track artwork overrides with
  previews, missing/inaccessible states, repair paths and safe cleanup.
- Managed lyrics import/discovery, LRC/TXT editing, karaoke display, atomic
  export and native save dialogs.

### Import

- Review-first local import: filename/folder inference, local lyrics/artwork
  sidecars, provenance, conflict notes, credits/owner selection, per-candidate
  release type, bulk metadata and lyrics/artwork actions.
- Exact/byte-length-aware duplicate detection, cancellable fingerprinting,
  progress and stale-plan rejection.
- Cancellable review-first TUI importer with explicit decisions, progress and
  honest final-transaction limits.
- A cancel request that arrives between copy preparation and catalogue
  publication now aborts before the irreversible commit and removes unpublished
  copies; the commit phase is explicitly non-cancellable.

### Playback and experience

- WAV, FLAC, MP3, AAC/M4A, Ogg Vorbis and Opus playback, seek, gapless/crossfade,
  queue identity, history, ratings, favorites, playlists and oscilloscope.
- `--audio-diagnostics` in the GUI and TUI reports enumerated devices, the
  selected/default stream, sample rate/channels, and whether stream startup
  actually succeeded.
- Compact dark GUI (`#ff66cc` accent), terminal interface, native pickers,
  keyboard navigation and dirty-edit protection.
- TUI path-based Artist name/aliases/description/image, Album title/release
  type/cover, Track artwork override and managed-lyrics replacement workflows,
  all through the shared Controller.

### Release engineering

- Canonical Flux icon set (SVG, PNG, ICO, ICNS), window/taskbar identity and
  `--version`/`--help` release probes.
- Portable Linux archive, `.deb` and `.rpm` packaging with desktop/AppStream
  integration, documentation, license notices and SHA-256 checksums.
- Windows resource/manifest and portable/Inno Setup packaging scripts.
- macOS `Flux.app`, ZIP/DMG, Info.plist, signing hooks and universal-binary
  support.
- Manual-dispatch CI packaging jobs and platform artifact verifiers.
- Disposable Ubuntu/Fedora package-manager lifecycle verification with real
  `.deb`/`.rpm` install, synthetic older-version upgrade, reinstall and removal.
- Optional Authenticode/Developer ID signing paths that fail closed when signing
  is explicitly required; credentials remain external.
- Reproducible Linux artifacts with `SOURCE_DATE_EPOCH`, including normalized
  RPM build time/host.

No release tag or public binary publication is created by this repository.
