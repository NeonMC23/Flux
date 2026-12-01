# M33 — Visual identity and interaction overhaul

This milestone started from a fresh audit of the running application on
CachyOS/Hyprland. It fixes the perceived colour shift, replaces inconsistent
per-screen card code with shared variants, makes accent state genuinely
accent-driven, completes the favourite state, redesigns the Import
Artist/Album pickers and introduces the Living Field Audio Atmosphere.

## Colour discrepancy

The “lighter, paler, pinker” appearance was not caused by theme persistence,
the palette, an OS appearance setting or a profile in the screenshot path.
Pixel sampling and a reference image proved the wgpu Vulkan Wayland surface was
encoding sRGB values a second time:

| Token | Configured | Vulkan capture | GL capture |
|---|---|---|---|
| Background | `#0c0a10` | `#3c3646` | `#0c0a10` |
| Sidebar | `#121016` | `#4a4652` | `#121016` |
| Card | `#18151e` | `#55505f` | `#18151e` |
| Pink accent | `#ff66cc` | `#ffa9e7` | `#ff66cc` |

Linux Wayland therefore selects GL at startup unless `WGPU_BACKEND` or
`FLUX_RENDERER` explicitly asks for another backend. Full measurements,
precedence and limitations live in
[`docs/m32-renderer-color-investigation.md`](m32-renderer-color-investigation.md).

## Accent propagation

- `accent_button_style` hover and pressed shades are derived from the active
  accent with sRGB mixing; they are no longer fixed Flux Pink.
- Seek and volume sliders use the same derived hover shade.
- Text on a solid accent uses the shared `on_accent()` token.
- Navigation, selection, checked rows, progress bars, focus borders, icons,
  sliders, menus and popovers read the same runtime accent.
- Placeholder artwork tiles for groups and lyrics are mixed from the active
  accent with neutral/cool/warm targets, removing the fixed pink/violet palette
  that could leak into an Amber or Teal session.
- The amber preset was captured at exactly `#f6c15f` on buttons, transport,
  progress and slider rails; no fixed pink remained in those surfaces.

## Audit matrix

| Component | Problem | Root cause | Correction |
|---|---|---|---|
| Album grid | Cards of different heights; play button moved with title wrapping | Per-screen card code with intrinsic text height and nested controls | One full-card button, fixed card height, one-line clipped title/relation, shared footer |
| Artist grid | Hover covered only the inner avatar/name; play was a nested button | Interactive child inside a non-interactive card | Full-card button with shared hover surface; play moved to Artist detail |
| Dashboard media cards | Text could paint into the neighbouring card; heights varied | Character truncation without width clipping | Clipped one-line text container, fixed card height, footer duration/play |
| Dashboard sections | Widths depended on content and heights varied | No shared width/height rule | `FillPortion(1)` width and fixed section height |
| Track grid | Titles/metadata could overflow; selected border was visually loud | Text without clipping; accent border used for three states | Clipped lines, fixed card height, accent-soft selection, border reserved for current/hover |
| Track list | Selection used a full accent outline around the row | One style for checked/current/focused | Tinted selected row, no outline; current uses accent text and playback marker |
| Favourite controls | Only the outline icon appeared active | One outline SVG for every state | Solid `heart-filled` SVG and accent tint in rows/cards |
| Import Artist picker | Search + large pick list + large creation button competed | Three controls for one choice | Search + compact `+`, direct result rows, dedicated centred creation dialog |
| Import Album picker | Free-text title, filter, pick list and creation button were mixed | Creation and selection shared one area | Search + compact `+`, No Album and existing Album rows, dedicated creation dialog |
| Smart Collections | Text length could change card height | No fixed card variant | Fixed collection card height and clipped preview |
| Audio Atmosphere | Blank black box, or a second scope | Home reused the player visualizer | Original bounded Living Field environment with its own ambient phase |

## Card system

Shared constants define genuinely different variants rather than one universal
shape:

- artist card height `226`;
- album card height `258`;
- track card height `272`;
- dashboard media card height `172`;
- dashboard section height `196`;
- collection card height `204`;
- shared `CARD_RADIUS` and `CARD_PADDING`.

Widths remain responsive (`FillPortion` inside responsive grids, fixed width for
the wrapped dashboard shelf). Every card clips its one-line text, reserves the
footer row with a flexible spacer and uses the same full-surface hover style.
Album and artist cards now open their detail page from anywhere on the card;
their Play actions remain on the detail page. Track cards still play directly.

## Typography and overflow

`clipped_card_text` combines character truncation with a clipping container.
This matters because proportional glyph widths, emoji/CJK and raised interface
scales can exceed a character-count estimate. Track-list title, credits and Album
columns are also clipped in their allotted portion. Long-title, long-artist and
missing-metadata data was imported specifically to exercise the layout.

## Favourite state

A vendored solid-heart SVG is tinted with the active accent when the Track is a
favourite. Inactive remains a neutral outline. The same variant is used in the
Track list and Track grid footer; tooltips still explain the action.

## Import entity creation

The Source → Analyze → Organize → Review → Import structure and multi-source
accumulation are unchanged. In Organize:

- Artist selection is a search field plus direct result rows.
- A compact adjacent `+` (tooltip “Create new Artist”) opens a centred modal.
- Album selection offers No Album plus matching Albums; a compact `+` opens the
  Album modal.
- Creation pre-fills from the search text or current proposal.
- Creating returns with the new entity applied to the selected/checked Tracks.
- Cancel preserves the previous selection and the whole draft.
- The image Clear action removes only the image instead of cancelling the
  dialog.
- Existing stable IDs, credits, participants, provenance, generation refresh,
  draft recovery, preflight, retry and atomic publication are untouched.

## Living Field Audio Atmosphere

The Home card is no longer the player's selected scope. It is an original,
fixed-density environment:

- deterministic hashed cells on a bounded grid (max 112 × 12, effectively
  bounded by the 132 px panel);
- three soft colour washes establish depth;
- two organic ribbons decide which cells are awake, so the result is not a
  regular grid or random noise;
- three depth bands vary size, colour temperature, opacity and glow;
- energy opens the cloud, low frequency swells it, high frequency adds a small
  jitter/shimmer and peaks brighten near cells;
- distant cells mix toward cool blue, near cells toward the active accent and
  warm highlights;
- no cells are allocated at runtime and nothing runs in the audio callback;
- an 80 ms atmosphere timer advances a separate phase, including idle ambience;
  pause slows to a near-still drift, stop keeps a slow ambient current;
- Reduced Motion stops the atmosphere timer and leaves a still field;
- the player strip keeps the user-selected Wave/Ambient Orbs/Pixel Wave mode,
  so the Home environment remains visually distinct from all three.

The label reports the player mode separately from “LIVING FIELD”.

## Validation

- Exact colour checks at 1908×1028 and 950×1028.
- Amber rendering captured across buttons, transport, progress, sliders and
  navigation.
- Album cards checked idle/hovered; hover covered the full card surface.
- Long titles and long artist names imported into the live library and checked
  in Home, Albums and the Queue.
- Create Artist and Create Album inspected as centred modal dialogs with the
  review workspace visible underneath.
- CI and workspace tests are recorded in the campaign report.

## Remaining work

- A richer Photo/Contrast and high-DPI validation matrix.
- Manual screen-reader and keyboard-only audit.
- More atmosphere tuning after physical playback/listening review.
- Playlist and Smart Collection hover/selection visual review at narrow widths.
- Native Windows/macOS visual runtime validation.

## Additional review iterations

After the first pass, the following issues were found and corrected:

- Dashboard ranked labels and smart-collection previews could paint past their
  column; both now use clipped one-line containers.
- Home's continue-listening title/metadata could change the hero height; both
  are now one clipped line.
- Artist discography cards clipped their metadata line; their fixed height now
  reserves both text lines.
- Smart Collection footers used “1 tracks”; counts are now plural-aware.
- Search result artist/album rows were unconstrained at narrow widths; both
  title and metadata are clipped.
- The Album creation dialog reserved a fixed 760 px height and left a large
  empty panel below the form; it now shrinks to content with an 860 px ceiling.
- The settings Visualizer copy still implied that Home reused the player
  visualizer; it now explains that Home uses the independent Living Field.

Narrow validation at 920×650 covered Home, Tracks, Artists, Albums, Album
detail, Playlists, the player bar and the playlist creation dialog. Cards
reflowed to two columns, the right rail folded away, the compact Track table
kept title/artwork/time/menu usable, and no title bled into adjacent metadata.
Wide validation at 1908×1028 covered Home, Artists, Albums, Album detail,
Artist detail, Smart Collections, Playlists, Settings, Import Source, Organize,
Review and both entity dialogs.

Runtime screenshots are kept in [`docs/evidence/m33/`](evidence/m33/README.md):
Home with Wine/Pink, the idle Living Field, full-card Album hover, Artist
detail, compact 920×650 Track/Album layouts and the Artist creation modal.
