# M32 — Live embedded-artwork fallback

This milestone completes the artwork gap tracked by issue #10. M30 added
deterministic inheritance across managed artwork, and import review already
materialized accepted embedded pictures as managed files. Catalogue rows that
never received managed artwork still showed only the neutral fallback, even when
their audio carried a usable embedded picture.

## Resolution order

The GUI now resolves display artwork in this order:

1. Track-specific managed override.
2. Explicit Album cover.
3. Track-derived Album artwork (first Track in canonical Album order with an
   explicit override).
4. Physical owner's Artist portrait, then remaining Album participants.
5. **Embedded picture fallback**, bounded and read-only:
   - Album: the first playable Track in canonical Album order.
   - Artist: the first playable Track of the first associated Album in stable
     Album order (owned, then participating, then credited; sorted by
     `AlbumId`).
   - Standalone Track: its own audio file.
6. Neutral icon tile.

Steps 5 and 6 are display-only. They never create a managed cover, never copy
or rewrite audio, and never change canonical metadata or artwork references.

## Bounds and caching

Embedded extraction reuses `flux_library::read_embedded_artwork`:

- audio containers above 512 MiB are skipped;
- embedded payloads above 16 MiB are skipped;
- only PNG, JPEG and WebP signatures are accepted;
- decoded dimensions are limited to 4096 px per side and 16 megapixels;
- the GUI thumbnails to at most 512 px before creating an RGBA image.

Extraction and decoding run on the existing artwork worker task, never on the
audio callback or the UI update path. The cache key includes the artwork owner,
the audio path, its modification time and its length, so replacing or touching
an audio file invalidates the cached picture. A container without a picture is
negative-cached as an empty entry without presenting a decoding error; the
neutral tile remains visible.

## Visible work is bounded

- The Album pass already loads at most six pending targets per tick.
- Additional Artist/Track targets share the existing twelve-task limit.
- Only visible pages, the current Track, the queue slice, the selected
  Artist/Album and the Track editor are requested.
- Loading a missing embedded picture never blocks navigation.

## Tests

- Embedded PNG extraction decodes through the same dimension and thumbnail
  bounds as managed covers.
- A container without a picture produces the quiet `no embedded artwork`
  sentinel rather than an error badge.
- Appending to the audio file changes the embedded cache key, proving
  invalidation is tied to the audio file.
- Controller fallback candidates follow canonical Album order and stable Artist
  association for Album, Artist and standalone Track lookups.
- Existing managed-artwork, inheritance, preview, replacement and cache-bound
  tests continue to pass.

Runtime validation imported `tagged.mp3` (a solid-colour PNG APIC fixture),
removed its managed Album cover through the Album editor, and confirmed the
Album detail and Track row still displayed the embedded picture while the
metadata label reported the embedded source instead of a managed cover. No
audio tag or audio file was modified.

## Known limitations

- Only the first playable Track is probed. If that Track has no picture but a
  later Track in the same Album does, Flux shows the neutral tile rather than
  parsing every Track in the Album.
- Embedded pictures are never promoted to managed artwork automatically. The
  user can still attach a file explicitly through the existing editors.
- Artist fallback is intentionally one album deep to avoid a resolution cycle.
- The extraction cost is bounded per visible target and cached, but a
  large-library benchmark of first-load tag parsing remains outstanding.
- No physical audio-device or native Windows/macOS artwork-rendering validation
  was performed in this campaign.
