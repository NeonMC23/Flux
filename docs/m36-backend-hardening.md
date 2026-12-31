# M36 backend correctness and lifecycle hardening

M36 addresses the six P0 backend findings from the M36 architecture and
reliability audit. The work is implementation plus deterministic regression
evidence; physical-device and native-platform validation remain manual backlog
items.

## Implemented outcomes

### Queue and foreground transition integrity

- The Controller now has an explicit foreground-overlap contract: the outgoing
  entry remains the model's current entry until `TransitionFinished`, while the
  engine transport already owns the incoming source.
- `after_queue_change` reconciles every queue mutation against the active
  transition. Reorder/append preserves a still-valid overlap; preload selection
  is computed from the incoming entry rather than re-preloading it. Removing or
  clearing the incoming entry cancels the overlap and reloads the surviving
  outgoing entry at its outgoing-timeline position. Removing the current
  outgoing entry stops through the normal selection path. Playlist replacement,
  stop, skip, seek and library installation explicitly cancel or reload through
  a clean generation.
- `TransitionFinished` and rejected `Transitioned` boundary races reconcile the
  authoritative model instead of silently returning or leaving a stale
  foreground entry.
- `clear_queue` protects the current model entry during audio recovery as well
  as normal playing/paused states. With playback stopped it remains ordinary
  pending state.

Regression coverage includes queue growth during crossfade, incoming removal
and clear, playlist queue replacement, a boundary-race event, clearing during
recovery, and existing rapid-action/stale-session tests.

### Crossfade pause, resume and timeline correctness

- While an overlap is active, pause/resume targets the composite engine state
  and never reloads the outgoing track from zero.
- Outgoing position is `from_position + incoming-relative engine progress` on
  the outgoing track's own timeline, with no clamp to the incoming duration.
- Foreground duration and seek use the outgoing track metadata; seeking during
  an overlap cancels the overlap, reloads the outgoing entry, and seeks it at
  the accepted outgoing position.
- Explicitly seeking, switching libraries or installing a new queue clears any
  foreground transition.

Tests cover pause/resume freeze and continuation without a new load session,
outgoing duration longer than incoming, seek during crossfade, and natural
completion.

### Compressed-format transition accuracy

Decoder facts and transitions now use container evidence rather than a generic
unknown-duration assumption:

| Format | Duration | Edge trimming |
|---|---|---|
| WAV / FLAC | Declared stream metadata | Native exact sample count |
| MP3 | Scanned Layer III frame count (Xing/Info count when consistent) | LAME-compatible delay/padding plus minimp3's 529-sample decoder delay |
| AAC in MP4/M4A | Raw track duration, or presentation duration from a single gapless edit-list entry | Edit-list `media_time` priming and presentation-duration tail trim |
| Ogg Vorbis | Final page granule | Final packet truncated to the final granule |
| Ogg Opus | Final granule minus `OpusHead` pre-skip | `opus-pure::Trim` pre-skip and final-granule trim |
| ADTS AAC | Scanned ADTS frame count | **No standardized delay/padding metadata; edges untrimmed and not claimed sample-accurate** |

An MP3 without a usable LAME tag, an MP4 with no or complex edit list, or a
container whose timing metadata is missing still reports any scanned/raw
duration available but is not claimed as sample-accurate gapless. Stream
parameters still must not change mid-file.

The committed `reference-tone.*` fixtures are synthetic 2 s 440 Hz sources with
real container timing metadata. Decoder tests assert exact trimmed frame counts,
scanned durations and non-silent trimmed edges for MP3, Vorbis, Opus and MP4
AAC, and the deliberate untrimmed raw count for ADTS. Engine tests assert every
compressed format now enters the crossfade path with a non-zero overlap.

### Schema-1 playlist migration

- Schema upgrade now reads the playlist entity at its canonical file path
  (`playlists/playlist_<id>.flux`) instead of appending `/playlist.flux`.
- The committed schema-1 fixture now contains a playlist with unknown fields;
  the test asserts preserved identity, name, track order, migrated schema and
  unknown-field content across upgrade and reopening.
- The schema-one downgrade test helper uses the same corrected path and one
  migration test now creates and verifies a playlist through that helper.

### Uniform decoder validation and panic containment

- WAV and FLAC opens run under the same `catch_codec_panics` boundary as other
  codecs.
- WAV validates sample rate, channel count, supported sample format/bit depth
  and avoids oversized normalization shifts. FLAC validates sample rate,
  channels and the 4–32-bit FLAC range before normalization.
- Malformed WAV/FLAC headers produce typed `DecodeError::Malformed` results;
  targeted tests cover low rates, too many channels, unsupported depths and a
  hostile 32768-bit header that previously risked a shift panic. Existing
  hostile-input mutation coverage now includes valid WAV/FLAC headers.

### Complete canonical cleanup protection

- Cleanup now derives a live reference set from the active catalogue's artist,
  album, track, playlist and rating records, reading each live entity for artist
  images, album covers, track artwork and lyrics alongside audio, records,
  ratings and playlist paths.
- Any cleanup target still present in that set is refused, the committed state
  remains readable with a cleanup warning, and writes stay blocked until the
  journal is resolved.
- Adversarial cleanup-journal tests cover every live resource class: track
  audio, track record, lyrics, track artwork, album record, album cover, artist
  record, artist image, playlist and ratings.

## Validation and evidence

Implementation was verified locally with the existing deterministic test
suites after each coherent unit, then with workspace-wide formatting, Clippy and
tests. Hardware output, native Windows/macOS filesystem behavior, interactive
GUI/TUI flows and real crash/power-loss recovery are **not** executed by these
tests and remain manual validation work.

## Remaining limitations

- ADTS AAC has no standardized encoder-delay/end-padding metadata; its scanned
  duration supports crossfade decisions, but sample-accurate gapless edges are
  not claimed.
- Untagged MP3, and MP4 with no or complex edit lists, likewise do not claim
  sample-accurate trimming.
- All trimming and transition guarantees are verified against deterministic
  synthetic/reference files and the null backend, not physical devices.
- A normal crossfade still requires a known duration of at least the 1 s
  prebuffer plus the intended overlap; shorter/unknown-duration sources use the
  fallback gapless path.
- Manual cross-platform and physical-device checks remain in
  [`release-readiness.md`](release-readiness.md) under the M36 checklist.

## M36 validation gates closed

1. Queue mutations during active overlap, recovery and stopped states reconcile
   consistently with stable `QueueEntryId` identity.
2. Crossfade pause/resume, seek, completion and outgoing timeline behavior are
   covered by regressions.
3. Compressed formats have reference-backed duration and format-specific trim
   rules, with ADTS limitations explicit.
4. Schema-1 playlist migration is fixture-backed and helper-corrected.
5. WAV/FLAC initialization is validated and panic-contained.
6. Canonical cleanup protection covers every live managed resource class.

## Next backend roadmap

1. **M37 reliability follow-up (completed):** pre-journal canonical crash
   window, portable backup fallback classification, same-root history write
   protection, bounded canonical backups, engine recovery intent/output
   reinitialization, and cancellable long seeks are addressed in
   [`m37-backend-reliability.md`](m37-backend-reliability.md).
2. **Import/UI consistency:** durable draft artwork provenance, shared
   baseline/preflight policy, TUI cache/event invalidation, uniform sidecar
   symlink policy and library identity in queue/history.
3. **Scale and performance:** benchmark 10k/50k/100k-track libraries, add
   indexes and incremental canonical state, and move long import/GC work off the
   UI thread without weakening transaction guarantees.
4. **Validation:** execute the M36 manual checklist on real audio devices and
   Linux/Windows/macOS filesystems; add automated fixtures for any platform
   defect reproduced.
