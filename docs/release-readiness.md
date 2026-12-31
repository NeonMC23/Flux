# Flux release-readiness audit

This audit is evidence-backed and does not authorize publication. No tag,
release, store listing, signing credential or public binary was created. The
authorized signing/notarization procedure is in
[`signing-and-notarization.md`](signing-and-notarization.md).

## Release blockers

M21 suspended the public release pending renewed product validation. M22 added
canonical schema 2 with explicit Album participation and an automatic schema-1
upgrade. M23 completed a Home-first GUI/TUI visual redesign. M24 hardened import
duplicate review, queue/context interaction, collaborative participant changes
and keyboard operation. M25 moved navigation toward listening, added a vendored icon set,
player-integrated Queue/Lyrics, detail-first Artist/Album pages, stable-ID Track
entity selectors and safer embedded-artwork reuse. M26 raised readability, added
text scale and accent presets, restored Track artwork/durations, stabilized the
player geometry, added sortable headers and refreshed identity/context menus.
M27 added Tab focus traversal, keyboard queue/Track-action operation, a reduced
motion preference, TUI import participant selection and stronger identity
resource validation. M28 completed a playback lifecycle audit, made TUI audio
availability explicit and extended reduced-motion behavior to both interfaces.
Human usability, screen-reader, physical-device and native Windows/macOS
interaction audits remain pending. Synthetic migration, rollback and commit-recovery tests pass, but
human validation of collaborative Album workflows and real user libraries is
still required before any public artifact is authorized.

No source, metadata, license, packaging-script or CI blocker was found in this
development environment.

The following external states remain unresolved and must be treated as blockers
for a **public signed release**, not for development validation:

- Windows binaries are unsigned; SmartScreen warnings are expected.
- macOS artifacts are ad-hoc signed only and not notarized; Gatekeeper
  assessment does not pass.
- No authorized signing identity, Developer ID or notary credentials are present.
- Windows and macOS runtime behavior has CI coverage but no interactive native
  audit in this cycle.
- Acoustic/device quality and human usability are not validated.

## Important pre-release improvements

- Schema 2 migration is automatic and transactionally safe, but there is no
  automatic downgrade after commit. Recovery from a completed upgrade requires
  the pre-upgrade catalogue backup or an external library copy.
- Single-track ownership transfer remains GUI-only. Album and Artist transfer
  decisions are available in both frontends.
- TUI import uses typed paths instead of native file pickers and has no
  multi-selection or drag-and-drop.
- The TUI is keyboard-only; no mouse support is claimed.
- `flux-tui/src/main.rs` remains large even after module extraction.
- No screen-reader or full focus-order audit has been performed.
- Windows installer and macOS bundle scripts are prepared but signing and
  notarization require external credentials.

## Deferred manual validation

- First launch, library creation and switching on each native OS.
- Installation, upgrade, rollback and uninstall on real package managers.
- Audible playback, device hotplug, recovery and acoustic quality.
- Every GUI/TUI manual workflow in the deferred checklist.
- Terminal emulator/font coverage beyond the captured Linux PTY sessions.
- Accessibility, screen-reader and high-contrast validation.

### M29 redesign and native-window checks

Artwork:

- Open Home, Tracks, Artists, Albums and Queue and confirm artwork appears
  without playing or clicking the associated Track.
- Scroll large collections and confirm progressive loading without stalls.
- Navigate away and back; confirm cached covers are reused.
- Replace an Album cover while it is visible and confirm the new image appears.
- Observe memory and responsiveness during prolonged scrolling.

Crossfade:

- Seek close to the end of a Track and allow crossfade into the next Track.
- Confirm the next Track's progress starts near zero and advances normally.
- Confirm the displayed Track identity and queue entry stay consistent.
- Repeat with gapless mode and with a seek inside the final crossfade window.

Tracks and view modes:

- Compare List and Grid modes, filters, sorting and hover/focus/selection.
- Restart Flux and confirm each view preference persists.

Import:

- Run the five steps with a varied directory; navigate backwards and forwards.
- Change duplicate decisions, Artist/Album organization and artwork between
  steps; confirm the plan is preserved.
- Cancel during analysis and during copy; confirm no partial catalogue publish.
- Verify partial failures and the final result summary.

Settings and configuration:

- Resize Settings at small, medium and large window sizes; confirm the
  centered two-column composition and stacked fallback.
- Use the native library folder picker and confirm Open/Create remains explicit.
- Collapse and expand the audio-device selector; verify explicit selection,
  unavailable devices and recovery reporting.

Visual and interaction quality:

- Verify anchored Track menus open near the invoking row and flip/fit near
  window edges.
- Review queue open/close transitions with Reduce motion both enabled and
  disabled.
- Review every scroll area at small and large window sizes.
- Confirm the in-app logo follows each accent preset with adequate contrast.

Native Import window:

- Move, resize, minimize, maximize and close the Import window.
- Verify focus, keyboard routing and that main-window shortcuts remain usable.
- Confirm closing Import or the main window leaves no inconsistent state.
- Validate on Linux, Windows and macOS when those environments are available.


### M30 transformation checks

Library lifecycle:

- Create a library in an existing empty music folder and confirm no
  `.flux-create.lock` or other technical file appears beside/in it.
- Cancel creation, induce a creation failure, and kill the process during
  creation; confirm the next creation can acquire the lease.
- Delete or unmount the active library while Flux is open; confirm playback
  stops, setup opens and no stale tracks remain navigable.
- Reopen the restored library and verify catalogue, queue and duplicates.

Artwork:

- Verify Track override, Album cover, Album-from-Track, Artist portraiture and
  Artist-from-Album inheritance in each view and editor source label.
- Change/remove the winning artwork, reorder Album tracks, add/remove
  membership and participants; confirm the effective image updates.
- Confirm derived images are not copied into explicit overrides.

Import:

- Create an Artist with/without portrait; reject a duplicate name; reuse the
  new Artist for later Tracks in the same session.
- Create an Album with owner, release type and participants; confirm immediate
  availability and no duplicate Album for case/whitespace variants.
- Bulk-assign Artist/Album across checked Tracks; verify different physical
  owners are skipped with a warning rather than partially published.
- Resize the native Import window and verify the full-workspace layout.

Catalogue:

- Type into Search, filters and every editor field; confirm Q/digits/E/M etc do
  not trigger global actions or lose focus.
- Verify Tracks toolbar stays on one row at supported desktop widths.
- Scroll Tracks/Artists/Albums/Queue/Playlist until the end; confirm incremental
  loading reaches the complete collection.
- Review long titles at 80%, 100%, 133% and 140% display scale and at narrow
  window sizes.

Playback and queue:

- Allow a crossfade to start; confirm the outgoing title/progress remain until
  the overlap ends, then the incoming Track appears at its actual position.
- Seek near the end before crossfade; repeat with gapless playback.
- Pause during playback and confirm the oscilloscope freezes; resume.
- Enable Reduce Motion and confirm the visualizer area disappears.
- With a Track playing, add pending entries and Clear pending; confirm playback
  and the active QueueEntryId continue. With playback stopped, confirm clear
  removes the selection.

Native window and TUI:

- Move/resize/minimize/maximize/close the Import window on Linux, Windows and
  macOS; verify focus, Escape and main-window shortcuts.
- Run the TUI at 120x36, 80x24 and 40x12; verify active/pending clear labels and
  shared settings remain coherent.


### M31 import, theme and visualizer checks

Import reliability:

- Create multiple Artists and Albums, assign types/artwork/participants, then
  import; confirm the batch publishes instead of failing as stale.
- Force a missing source, deleted Artist, deleted participant, missing artwork
  and ambiguous Album title; confirm preflight lists every issue and preserves
  the draft.
- Trigger a commit failure; confirm Back to Organize, Retry Import and Discard
  draft behave without losing metadata or source selections.
- Restart the application mid-draft; document that in-memory drafts are lost
  (disk recovery is not implemented).

Multi-source:

- Add files, folders, another folder and dropped files in one session; confirm
  nothing auto-advances.
- Select overlapping parent/child folders and duplicate files; confirm skips.
- Remove sources, clear all, analyze, go back and add more sources.

Selectors and collaboration:

- Verify Artist/Album selected values replace placeholders, filtering preserves
  the selected value, and creation appears immediately.
- Confirm Track credits and Album participants remain distinct and a
  different-owner Track is skipped with a warning when applying an Album.

Theme and visualizers:

- Switch every surface preset and custom accent; verify contrast, logo,
  controls, queue, menus and visualizers update.
- Reject a too-dark custom accent.
- Switch Wave/Ambient Orbs/Pixel Wave and verify persistence.
- Play music and confirm real energy drives size/alpha/quantization; pause and
  confirm freeze; stop and confirm idle; enable Reduce Motion and confirm no
  visualizer area.
- Inspect at 900×650, 700×500 and minimum supported sizes.

Playlists:

- Verify card artwork composition, count, duration, Play, detail header and row
  artwork.
- Test empty, duplicate, missing-Track, reordered, renamed and deleted playlists
  before and after restart.

Typography/cards:

- Inspect monospace durations, long titles, card clipping and themed surfaces at
  80/100/133/140% scale.

### M36 backend hardening manual checks

These checks are **not executed by the deterministic test suite** and remain
required before claiming physical-device or native-platform validation. See
[`m36-backend-hardening.md`](m36-backend-hardening.md) for the implemented
contracts.

Crossfade lifecycle on real output:

- Pause during an audible crossfade and resume; confirm the outgoing track does
  not restart and both decks continue from their frozen positions.
- Seek while a crossfade is active; confirm the outgoing track seeks on its own
  timeline and the overlap is cancelled cleanly.
- Remove or clear the incoming queue entry during a crossfade; confirm the
  outgoing track continues near its current position. Repeat with playlist
  replacement and track/artist deletion.
- Switch libraries, stop, skip and shut down during a crossfade; confirm no
  stale transition or old incoming audio survives.

Compressed format transitions:

- Play MP3 (LAME-tagged and untagged), AAC/ADTS, MP4/M4A with and without a
  gapless edit list, Ogg Vorbis and Opus through real devices.
- Confirm configured crossfade enters the overlap on compressed formats and
  that gapless handoffs do not insert avoidable silence where authoritative
  timing metadata exists.
- Confirm ADTS AAC and untagged/unsupported-edit-list files remain playable and
  are described as untrimmed/not sample-accurate rather than falsely gapless.
- Listen across track boundaries for encoder-delay ticks, truncation and
  padding; record the encoder/container versions used.

Persistence and decoder recovery:

- Upgrade a schema-1 canonical library containing a playlist; confirm playlist
  identity, name, order and file content survive and reopening is clean.
- Exercise malformed WAV and FLAC headers on the target OS; confirm typed
  playback errors without crash or runaway allocation.
- Exercise cleanup recovery on copies with live artwork, lyrics, playlists and
  ratings; confirm no referenced resource is deleted.

Native filesystems and large files:

- Repeat the above on Windows and macOS filesystems, including real audio
  devices and long compressed tracks, and compare against the documented
  limitations rather than the null backend.

### M37 backend reliability manual checks

These checks are not executed by the deterministic test suite. See
[`m37-backend-reliability.md`](m37-backend-reliability.md) for the implemented
contracts and remaining limitations.

Canonical transactions and backups:

- Interrupt a disposable library during transaction preparation on the target
  OS/network filesystem; confirm a pre-journal directory reopens deterministically
  and unknown/malformed journals fail closed without deleting data.
- Force a blocked rollback (read-only directory/removable media), restore access,
  and confirm retry restores the old state; inspect no leftover restore temp
  files under normal operation.
- Generate more than five catalogue generations; confirm only the newest five
  generation snapshots plus `catalog.flux.bak` remain, unrelated backup files
  survive, and an active transaction blocks pruning.
- Restore an older catalogue snapshot with the public API; confirm invalid
  snapshots make no changes and a valid restore is reversible through the newly
  written prior-generation backup.

Portable recovery and history:

- Make the primary catalogue unreadable (permissions) with a valid backup;
  confirm open reports I/O and does not roll back. Repeat with a corrupt primary
  and unreadable backup.
- Corrupt a backup after read-only recovery opens; confirm acknowledgement
  refuses to replace the primary.
- Corrupt `history.flux`, reopen the same canonical root without restarting the
  process, and confirm protection holds through save attempts and shutdown.

Audio recovery and seeks:

- Disconnect/reconnect a real output device while playing; confirm bounded
  automatic recovery, explicit retry after exhaustion, and that Playing/Paused
  intent/position survive until explicit stop/switch. Verify old callbacks cannot
  restart audio after reinitialization.
- Seek near the end of a long compressed file and immediately Stop, Load another
  track, seek again, and shut down; confirm each command responds promptly and no
  stale seek position/events leak into the new state.

### M38 import integrity manual checks

These checks are not executed by the deterministic suite. See
[`m38-import-integrity.md`](m38-import-integrity.md) for the implemented
contracts and remaining limitations.

Draft and artwork provenance:

- Build a review with a sidecar cover, an explicitly selected image and an
  embedded-art suggestion; terminate Flux and restore the draft. Confirm the
  sidecar/embedded suggestions are re-derived, the manual image is attached only
  when its fingerprint still matches, and changed images are reported/cleared.
- Remove a sidecar suggestion explicitly, crash, restore, and confirm it stays
  removed. Delete/change artwork/source between review and copy/commit and
  confirm preflight or itemized publication failure with no partial import.
- Commit a reviewed import, simulate a crash before draft clearing, and restore;
  confirm already-published tracks are skipped, not duplicated. Repeat with an
  explicit "Import separately" duplicate.

Frontend consistency and caches:

- Run the same reviewed plan in GUI and TUI; confirm identical preflight
  blockers and allow/deny outcomes. Reopen a library or mutate history/import
  while the TUI Home/Most Played/Recently Played views are cached and confirm
  rows update without stale albums, artists, search or artwork references.
- Confirm GUI Organize baseline rebase succeeds only for the same active library
  and still rejects a changed target Album or unrelated library switch.

Sidecars and filesystem boundaries:

- Test in-tree nested sidecars, case-variant extensions, symlinked sidecars
  (valid and broken) pointing outside the source directory, and Windows
  junctions/reparse points. Confirm rejected sidecars are explained and external
  content is never copied.
- Repeat on case-insensitive macOS/Windows volumes and a path changed between
  discovery and commit.

Queue/history identity:

- Save canonical/portable queue and history, change only `library_id`, reopen,
  and confirm empty protected state with byte-identical files. Recreate a library
  at the same root with old unbound queue/history copied from an earlier
  incarnation (older mtime); confirm it is rejected/preserved. Confirm a normal
  legacy upgrade with newer unbound files migrates to schema 2 on next save.
- Verify explicit stop/queue edits after a rejected identity do not overwrite the
  preserved file; perform partial backup restoration and confirm IDs from the
  other library are never attached.

### M39 scale and performance manual checks

These checks are not executed by the deterministic suite. See
[`m39-performance.md`](m39-performance.md) for the harness, baseline and
measured results.

- Generate or open a large local library (10k+ tracks), start the GUI and TUI,
  and observe startup, scrolling, search typing, sorting/filtering, rating and
  metadata edits, playlist edits, import review/publication and backup restore
  responsiveness. Compare with and without page cache where practical.
- Observe process RSS and temporary disk use while scrolling large views,
  opening search, importing a batch and running portable reconciliation; confirm
  memory returns to a bounded steady state after transient row/sort/import
  buffers are released.
- Confirm index/search/cache updates after import, metadata edit, deletion,
  library switch, recovery/reopen and backup restore in both frontends.
- Run the benchmark harness on the target native filesystem/CPU and record
  load/background conditions; do not treat the tmpfs/shared-host numbers as
  native-platform thresholds.

### M40 background-operation manual checks

These checks are not executed by the deterministic suite. See
[`m40-responsiveness.md`](m40-responsiveness.md) for architecture, benchmark
evidence and limitations.

- On a large native library (10k–100k tracks), start canonical import
  publication and confirm playback, queue edits, search, navigation and
  read-only views stay usable while the worker runs. Confirm conflicting
  metadata/playlist/rating edits show the explicit busy error and do not touch
  disk.
- Test Cancel during the worker's pre-commit phase: confirm the operation
  reports cancelled, no catalogue write occurred, the reviewed plan/draft
  remains available for retry, and the UI returns to a consistent state.
  Test a very large batch where cancellation is requested near commit and
  confirm it finishes atomically with a clear message.
- Observe progress/status and completion/failure notifications in both GUI and
  TUI, including a source changed after review, a stale generation, library
  close/shutdown during publication, and a second operation attempt while busy.
- Run a background backup restore through the Controller API or a future UI
  surface; confirm queue/history stale TrackIds are removed, current playback
  stops safely when its track is restored away, and notifications reach the
  frontend.
- Run the background benchmark harness on the target native filesystem and
  record peak RSS (including worker store duplication) plus load conditions.
  Check that allocator-retained RSS returns to a stable bounded level across
  repeated operations.

## Optional future enhancements

- Configurable TUI keybindings.
- TUI native-independent file browser/multi-selection.
- Further splitting entity actions out of `main.rs`.
- Word-level synchronized lyrics and karaoke parity.


## M20.1 actual CI artifact verification

Source revision: `2cb94ab75352ad6a32ae8f439a269e2501c911f6`.

The original push run `44901144010` had the packaging jobs intentionally skipped
because packaging requires `workflow_dispatch`. Private packaging runs were
dispatched on the exact candidate SHAs; the final artifact set was produced from
the docs-complete HEAD:

- Run: `44904831642`
- Event: `workflow_dispatch`
- Result: success
- Packaging jobs: Linux x86_64/ARM64, Windows x86_64/ARM64, macOS ARM64

Artifacts were downloaded outside the repository and their published checksums
verified:

| Artifact | SHA-256 verified |
|---|---|
| `Flux-0.1.0-linux-x86_64.tar.gz` | `cd9e3f6069cdc3e57368256b8526e84487902e9a660a12ad23b5243509e43727` |
| `Flux-0.1.0-linux-x86_64.deb` | `28d0c309bf8a4dd8925a9b582feaf2462bda5932e5e3cacefcb0be7a8ca2255a` |
| `Flux-0.1.0-linux-x86_64.rpm` | `b57f9afe5025847b316decf07a84781578b7a086496bb0668152b8e32d7a4623` |
| `Flux-0.1.0-linux-aarch64.tar.gz` | `4c8b48843c2bc0a2f6ed6f9e3274bf7d6703b114664b359074e202a37e923aa0` |
| `Flux-0.1.0-linux-aarch64.deb` | `5739888d3c84332a958bb8f256f9f0cb6175de7d9d0ed6eea76ceb16ccaf31a9` |
| `Flux-0.1.0-linux-aarch64.rpm` | `cb9725cb8894a3961467e668f7d89da67c0f1492cb37e058882ef7b53e2b557d` |
| `Flux-0.1.0-windows-x86_64.zip` | `c0be0371e1424ab2c23c95aae2009c0ab219aed5e86ba82c0bf5f13f9f5bf9cf` |
| `Flux-0.1.0-windows-x86_64-setup.exe` | `63735c7b84aa00b6882a2f70f47e3bfdddf3bd83ea14e518fc9991fd77afe001` |
| `Flux-0.1.0-windows-arm64.zip` | `8eca67ada8bc3a168c615402f31040b971e91997a2731e25fec38199223c320c` |
| `Flux-0.1.0-macos-arm64.app.zip` | `56c57cd002ae3808bc7c068f4237dd13a406f86c7399eca99edeede4b7e4a191` |
| `Flux-0.1.0-macos-arm64.dmg` | `69f78b76632b1f1c8359483dd6f62436b23fc850bc6f266accefaf484965efab` |

### Linux actual artifacts

- x86_64 and AArch64 `.deb` metadata report version `0.1.0`, correct
  architecture and `libc6 (>= 2.39)`.
- AArch64 and x86_64 binaries report `Flux 0.1.0 (io.github.neonmc23.flux)`.
- The actual x86_64 CI `.deb`/`.rpm` passed the disposable package-manager
  lifecycle in Ubuntu 24.04 and Fedora 44 containers: install, synthetic
  upgrade/reinstall, sentinel preservation, removal and package-database state.
- The portable archive extracted with expected permissions and version identity.
- CI itself ran packaged GUI first-run validation under Xvfb.
- The AArch64 artifacts were inspected for metadata/architecture but not
  executed on this x86_64 host.

### Windows actual artifacts

- x86_64 ZIP/installer and ARM64 ZIP downloaded and checksum-verified.
- PE inspection: x86_64 GUI is PE32+ x86-64 GUI subsystem; TUI is console
  subsystem; ARM64 ZIP contains ARM64 PE executables.
- Embedded version resources report `Flux`, `0.1.0` and `NeonMC23`.
- CI native x86_64 verifier passed portable GUI/TUI identity, Unicode path,
  icon, GUI first-run/reopen, installer install/reinstall/uninstall and
  user-data sentinels.
- Windows artifacts are unsigned; Authenticode status is `NotSigned`.
- ARM64 native CI verifier passed the portable GUI launch path.

### macOS actual artifacts

- ARM64 app ZIP and DMG downloaded; checksums verified.
- Bundle identifier `io.github.neonmc23.flux`, version `0.1.0`, executable
  `flux`, icon `flux.icns`, minimum macOS 11.0.
- Both Mach-O executables are arm64 with PIE.
- CI native verifier passed `--version`, ZIP expansion, DMG mount, and packaged
  GUI first-run/reopen with a non-ASCII home.
- Signature state is ad-hoc only. Gatekeeper assessment does not pass and
  notarization was not performed.

### CI publication safety

- The packaging workflow is manual-dispatch only.
- Repository permission is `contents: read`.
- Only private workflow artifacts are uploaded (14-day retention).
- No workflow creates a tag, GitHub release or public binary.
- Signing secrets are not present or printed.

## Verification status matrix

| Status | Evidence |
|---|---|
| Source validated | All six gates on `1aacbbf` |
| CI build validated | Run `44902493899` success |
| Actual CI artifacts inspected | All five platform artifact sets downloaded; checksums verified |
| Linux package lifecycle validated | Actual x86_64 `.deb`/`.rpm` installed/upgraded/removed in Ubuntu 24.04/Fedora 44 containers |
| Windows native lifecycle validated | x86_64 CI verifier install/reinstall/uninstall and GUI first-run/reopen |
| macOS native startup validated | ARM64 CI verifier first-run/reopen and ZIP/DMG mount |
| Signing verified | No: Windows unsigned, macOS ad-hoc only |
| Notarization verified | No |
| Human usability/acoustic validation | Deferred |

## M20 packaging audit finding

The local development host uses glibc 2.43. A host-built `.deb` therefore
declared `libc6 (>= 2.43)` and could not install on Ubuntu 24.04, the supported
Linux package baseline. This was a genuine host-artifact defect, not a source
defect.

`packaging/linux/build-packages.sh` now refuses to produce publishable packages
when the binary's glibc floor exceeds the configured baseline (default `2.39`).
Host-local diagnostic packages require the explicit
`FLUX_ALLOW_NEWER_GLIBC=1` override and must not be published. Release artifacts
must be built by the Ubuntu 24.04 CI packaging job, whose baseline matches the
supported Debian/Ubuntu target.

M20 runtime evidence on the Linux audit host:

- release TUI started through a PTY at 80×24 and exited cleanly;
- release GUI started under Xephyr with a fresh XDG root, created the first-run
  canonical library, remained responsive until the expected timeout, and wrote
  no stderr;
- no physical audio device or acoustic validation is claimed.

Local host-specific packaging validation passed:

- portable `.tar.gz` extraction and version identity,
- `.deb` and `.rpm` metadata/payload extraction,
- first-run GUI startup under a disposable X session,
- reinstall/upgrade sentinel preservation,
- application removal without deleting user library/config sentinels,
- SHA-256 checksum verification.

The podman package-manager lifecycle was attempted and correctly failed because
the host-built diagnostic `.deb` requires glibc 2.43. It cannot validate the CI
artifact from this host. The native CI packaging job and the deferred Ubuntu
package-manager validation remain the authoritative lifecycle evidence.

## Verified metadata and packaging inputs

- Workspace/app identity `io.github.neonmc23.flux`.
- Workspace version `0.1.0` consumed by Linux, Windows and macOS packaging
  scripts.
- MIT project license and generated third-party notices.
- Desktop file, AppStream metadata, macOS Info.plist template, Windows resource
  identity and canonical icon set.
- Linux `.tar.gz`, `.deb` and `.rpm` workflows; Windows portable/installer
  workflows; macOS app/ZIP/DMG workflows.
- Checksums and signing-state checks are present in the packaging scripts.
- CI covers Linux, Windows and macOS builds/tests, compile-only macOS x86_64,
  Clippy, CPAL compilation, dependency licenses and packaging metadata.

## Current release classification

The actual private CI artifacts for source `1aacbbf` have been downloaded,
checksum-verified and inspected. Linux x86_64 package-manager lifecycle passed
on disposable Ubuntu 24.04 and Fedora 44 containers. Windows x86_64 native
installer lifecycle and GUI first-run/reopen passed in CI; macOS ARM64 native
first-run/reopen and ZIP/DMG inspection passed in CI.

Verdict: **CI artifacts verified and ready for native validation.** A public
release still requires authorized Windows signing and macOS Developer ID signing
plus notarization, plus the deferred human/acoustic validation. No artifact is
claimed signed or notarized when it is not.
