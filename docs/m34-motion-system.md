# M34 — Motion design system

This document defines Flux's motion language and records the M34 implementation.
It is intentionally narrower than “animate everything”: each movement belongs
to a category, uses shared timing, and has a reduced-motion alternative.
M35 completes several areas that were limitations in M34 (shared transform
wrapping, staggered cards/lists, real visualizer crossfades and remaining
dialog/contextual surfaces); see
[`m35-motion-system.md`](m35-motion-system.md) for the follow-up architecture
and evidence.

## References and extracted principles

These are principle-level references, not copied assets, layouts or branded
compositions:

- **Liner / ambient music visual experiences** — depth through very slow motion,
  restrained luminance and a persistent sense of place. Flux keeps the Living
  Field subtle at idle and lets energy alter density/brightness rather than
  simply speeding everything up.
- **Linear** — micro-interactions feel immediate; spatial changes are short and
  use decelerating curves. Flux uses 140–320 ms, never long cinematic delays.
- **Modern operating-system transitions** — navigation moves forward/back with
  spatial continuity, while transient surfaces lift into place. Flux uses a
  short page rise and a compact modal lift.
- **Premium media players** — playback state is the emotional anchor; artwork
  and title changes should be acknowledged without replacing the whole view.
  Flux pulses the player identity and favourite affordance instead of
  re-laying-out the transport.
- **Spring-oriented interaction systems (Arc, Things, Raycast)** — interruption
  and reversal matter more than a specific spring constant. Flux samples the
  current scalar before retargeting so a rapid action never restarts from a
  stale origin.
- **Material motion guidance** — short enter/exit, decelerating emphasis, and
  reduced-motion alternatives. Flux applies these categories without adopting
  Material components.

## Categories

| Category | Flux examples | Timing |
|---|---|---|
| Micro-interaction | hover/pressed colour, favourite pulse | 90–160 ms |
| Component transition | visualizer reveal, modal lift, import stage lift | 190 ms |
| Navigation | page rise, sidebar destination indicator | 190–320 ms |
| Ambient | Living Field phase, player atmosphere | continuous, bounded |
| Major transition | navigation entry, playback identity flash | 320 ms |

## Shared primitives

`MotionValue` is the reusable scalar transition:

- `settled(value)` for initial and reduced-motion state;
- `restart_from(origin, target, now, duration, curve)` for a known entrance;
- `animate_to(target, now, duration, curve)` samples the current value before
  retargeting;
- `entrance(now, duration, curve)` starts from 0 when idle and retargets to 1
  when a previous entrance is still running;
- `value(now)` is a pure interpolation;
- `is_animating(now)` drives the timer lifecycle.

Easing curves:

- `OutCubic` — default for fades, lifts and the favourite pulse;
- `OutQuint` — page navigation and de-emphasised completion;
- `Linear` — only for tests/derived scalars.

There are no per-screen animation durations. The shared constants are
`MOTION_FAST` (140 ms), `MOTION_STANDARD` (190 ms) and `MOTION_EMPHASIS`
(320 ms).

## Implemented motion

### Navigation and pages

- Navigation changes are detected centrally by a hashed navigation signature
  (view, setup, group, artist, album, playlist, collection, lyrics, editor).
- The central page rises by 10 px and settles with `OutCubic` over 320 ms.
- The newly active sidebar destination fades its tint/border/text and a 2 px
  accent indicator over 190 ms.
- Rapid navigation retargets an in-flight entrance instead of restarting from a
  stale value.

### Player

- A Track identity change starts a 320 ms accent border/flash on the player
  artwork and a 6 px horizontal settle.
- The favourite toggle runs a 140 ms sine pulse on the affected heart, bounded
  to the matching stable TrackId.
- Play/pause/stop state changes draw a 190 ms accent halo around the transport
  cluster, then settle without moving the controls.
- Existing queue and context-menu motion uses the same shared animation
  primitives; the queue informs width/layout from its progress.

### Dialogs and import

- Playlist creation, lyrics import and Import Artist/Album dialogs lift by
  10 px over 190 ms from the backdrop.
- Import Source → Analyze → Organize → Review → Import stage changes lift the
  panel by 8 px over 190 ms.
- The context menu retains its anchored rise.
- No modal hides information behind animation; the final state is the same
  immediate layout.

### Visualizers

- Wave, Ambient Orbs and Pixel Wave reveal over 190 ms.
- Reveal scales the trace amplitude, orb opacity and pixel alpha rather than
  changing the layout.
- Visualizer mode selection remains persisted and uses the active accent.
- Player visualizers keep their existing pause/stop/reset semantics.

### Living Field

- Idle/playing energy is now smoothed through `atmosphere_energy` rather than
  jumping to zero on pause/stop.
- The separate atmosphere phase still uses the 80 ms ambient timer only while
  Home is visible and motion is allowed.
- Organic ribbons, depth layers, cool/warm mixing and peak highlights remain
  bounded by the fixed 112 × 12 grid ceiling.
- No audio callback or unbounded particle work was added.

### Tactile surfaces

- Shared card surfaces gain a subtle hover shadow and a slightly accent-tinted
  pressed background.
- Hover and press remain instantaneous colour feedback; spatial motion is
  reserved for context changes so rows and cards never move under the pointer.
- The solid favourite heart is accent-tinted; no hardcoded pink was introduced.

## Reduced Motion

When Reduce Motion is enabled:

- page, nav, dialog, player, visualizer and import-stage transitions snap to
  their final values;
- favourite pulses are disabled;
- queue and context-menu animation resolve immediately;
- the Living Field timer stops and the field is static;
- player scopes/visualizers are not animated;
- all actions, text and focusable controls remain in the same positions.

## Timer and performance

- One 16 ms `MotionTick` subscription exists only while at least one motion
  value is animating. It is removed when all settle.
- The Living Field uses one 80 ms timer only on Home when not reduced.
- Motion values are plain `Copy` scalars; no per-frame heap allocation.
- No animation state is created per visible card. Card feedback uses existing
  widget styles; the page and nav transitions are single global values.
- Visualizer draw work remains bounded by panel dimensions and the existing
  fixed grid caps.
- Animation never enters the real-time audio callback and never mutates the
  Controller’s playback/library state.

## Performance findings

On the Intel UHD / Mesa environment, CPU was sampled from `/proc/<pid>/stat`
over five-second windows:

- release GUI idle on the Home/Tracks surface: ~3.2%;
- release GUI during active playback with the player visualizer: ~11.4%;
- debug GUI idle: ~8.8%;
- debug GUI during active playback: ~39%.

The debug figures are dominated by unoptimized rendering and are not a
production benchmark. Release playback remained responsive in the inspected
session. The 16 ms motion timer is not present at rest; it is added only while
a motion value is animating. The Living Field’s 80 ms timer is limited to Home
when motion is allowed. These are single-machine observations, not a formal
GPU/CPU benchmark.

## Validation

Implemented on the same CachyOS/Hyprland GL-rendered environment used by M33.
`wf-recorder` captures and extracted frames are in
[`docs/evidence/m34/`](evidence/m34/README.md): an Albums → Tracks navigation
transition and the Living Field moving from ambient idle through 3% and 6%
playback energy. Static screenshots cannot prove easing quality; subjective
motion review remains partly manual. Physical audio listening, screen-reader
feedback and native Windows/macOS runtime motion remain deferred.

## Known limitations

The transform, stagger and dialog-scale limitations below were addressed in
M35 (see [`m35-motion-system.md`](m35-motion-system.md)); the remaining limits
are kept here for the M34 record.

- ~~Iced 0.14 has no generic opacity/scale transform widget~~ — superseded by
  `motion_transform`, which wraps `renderer.with_transformation` with inverse
  pointer mapping in M35. Opacity itself remains non-generic.
- Large spatial transitions remain restrained to avoid reflow jank.
- ~~No stagger animation is applied per card~~ — superseded by M35 bounded card
  and list-row stagger derived from page progress without per-item state.
- ~~Modal entrance uses a lift rather than a scale~~ — superseded by M35
  dialog lift + scale transforms around a fixed backdrop.
- Native menus/dialogs outside the Iced window remain unanimated.
