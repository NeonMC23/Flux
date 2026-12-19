# M35 — Motion system completion and experience refinement

M35 finishes the motion language introduced in
[`m34-motion-system.md`](m34-motion-system.md). It keeps the same
`MotionValue`/`MotionCurve` scalar engine and the same short timing scale; it
does not add an animation framework, per-widget timers or work in the audio
callback. The additions close the gaps left by M34: reusable spatial
transforms, staggered card/list entrances, true visualizer crossfades, the
remaining dialogs and contextual panels, a more organic Living Field energy
front, page-scroll reset on navigation, and expanded interruption/reduced-motion
coverage.

## Shared transform layer

`motion_transformation(bounds, translation, scale)` builds an Iced
`Transformation` that scales around the widget's layout centre and then
translates it:

```text
translate(center + translation) * scale(scale) * translate(-center)
```

`motion_transform(content, translation, scale)` wraps arbitrary Iced content in
a small `MotionTransform` widget. It:

- preserves the child's layout size, tag, tree state and children, so layout
  never reflows during an entrance;
- draws through `renderer.with_transformation`, and skips the transform wrapper
  entirely at the identity value (the settled fast path);
- maps pointer coordinates through `transformation.inverse()` for `update` and
  `mouse_interaction`, so hover, clicks and scroll hit-testing remain correct
  while content is moved or scaled;
- delegates `operate`, `overlay`, `size_hint` and `diff` unchanged.

This is the reusable fade/scale/transform layer that M34 documented as missing.
There is still no generic alpha primitive on the wrapper; opacity remains in
the custom visualizers and colour tokens.

## Choreography

All spatial entrances are derived from existing shared motion values and remain
short and interruptible.

| Surface | Motion | Timing |
|---|---|---|
| Central page | 10 px vertical settle, layout stable | `MOTION_EMPHASIS` (320 ms), `OutCubic` |
| Sidebar destination | tint/border/indicator retarget | `MOTION_STANDARD` (190 ms), `OutQuint` |
| Cards (Home media/recent cards, Artist/Album/Track grids, Smart Collections) | 8 px lift + 0.985 → 1.0 scale, staggered 60 ms per card, capped at index 8 | derived from page progress; settles with page |
| List rows (Track list and Artist/Album/Folder list) | 6 px lift, staggered 40 ms per row, capped at index 8 | derived from page progress; settles with page |
| Dialog surfaces (playlist create, lyrics import, batch review, album transfer, deletion, Import overlay, Import Artist/Album editor) | backdrop fixed; card lifts 10 px and scales 0.975 → 1.0 | `MOTION_STANDARD`, `OutCubic` |
| Import stage changes | panel lifts 8 px and scales 0.992 → 1.0; padding no longer changes | `MOTION_STANDARD`, `OutCubic` |
| Settings Appearance card | 4 px lift + 0.992 → 1.0 acknowledgement of theme/accent/visualizer/reduced-motion changes | `MOTION_STANDARD`, `OutCubic` |
| Queue overlay | panel slides 28 px from right + 0.985 → 1.0 scale | existing `queue_motion`, `MOTION_STANDARD`-scale curve |
| Lyrics overlay | panel slides 22 px from right + 0.985 → 1.0 scale | new `lyrics_motion`, `MOTION_STANDARD` |
| Anchored Track menu | panel rises 8 px + 0.985 → 1.0 from its fixed anchor | existing `menu_motion`, `MOTION_STANDARD`-scale curve |

Cards and list rows do not allocate per-item animation state. `stagger_local`
maps the single page progress into a bounded local progress (`delay` up to
48% for cards and 32% for rows) and every item is exactly settled when the page
reaches 1.0. Long libraries reuse the final stagger slot rather than
lengthening the choreography.

## Genuine visualizer crossfade

M34 revealed the new visualizer by scaling its own drawing amplitude. M35 adds
a real outgoing/incoming crossfade:

- `previous_visualizer_mode` records the renderer that was active before the
  latest mode change.
- The option panel background moved out of `FlowOscilloscope` into a shared
  `osc_panel_style` container, so all three renderers draw only foreground
  primitives over one surface.
- During a change both renderers draw in a `stack![]`: the outgoing layer uses
  `1 - progress` and the incoming layer uses `progress`
  (`visualizer_crossfade_opacities`). The outgoing renderer fades to zero while
  the incoming one grows in; there is no layout change and no second timer.
- Rapid mode switches retarget `visualizer_motion` from its sampled current
  value and replace the outgoing renderer with the renderer that was current
  at the new switch, so no stale layer becomes an incoming one.
- When the entrance settles, `update_motion_state` clears
  `previous_visualizer_mode`, leaving a single renderer. Reduced Motion clears
  it immediately and snaps to the incoming mode.
- Work remains bounded: at most two custom widgets over the existing panel
  dimensions, driven by the same captured sample window and the fixed Living
  Field caps. Pause/stop/reduced-motion behaviour is unchanged.

## Living Field refinement

The fixed deterministic Living Field now includes a slow travelling elliptical
energy front (`atmosphere_ripple`):

- the ring centre drifts gently across the panel, and its radius expands with
  the existing atmosphere phase;
- the ripple raises candidate-cell visibility, size, highlight warmth and alpha
  in proportion to the smoothed `peak`/`energy` values, so peaks propagate as a
  moving front instead of flashing independently;
- the field keeps the deterministic `living_cell_hash`, the 112 × 12 ceiling
  and organic depth layering;
- `AtmosphereTick` still runs at 80 ms only on Home when not in Reduce Motion,
  and never touches the audio callback.

At idle the ripple contribution is zero, preserving the calm ambient drift.
`atmosphere_ripple`, grid bounds and hash determinism are unit-tested.

## Page scroll reset on navigation

While validating navigation from a scrolled Settings page, the central
scrollable retained its viewport offset and opened Home part-way down. M35
stamps the top-level page scrollables with one shared `PAGE_SCROLL_ID` and
batches `operation::scroll_to(PAGE_SCROLL_ID, 0, 0)` whenever the navigation
signature changes. Nested panel scrollables (dialogs, queue, lyrics) are not
tagged and keep their own state. This makes page entrances always begin at the
top without changing the motion transform around the page.

## Reduced Motion

When Reduce Motion is enabled:

- page, nav, dialog, lyrics, queue, track-menu, settings, import-stage,
  visualizer and favourite animations resolve to their final values;
- `previous_visualizer_mode` is cleared, and the player visualizer area is
  removed as before, with the footer reporting that the waveform is static;
- the Living Field timer stops and the field is drawn without animation (only
  its static living cells/shape remain);
- navigation still resets the page scroll position;
- no `MotionTick` subscription is created because `motion_is_animating()`
  returns false.

## Timer lifecycle and performance

- The single conditional 16 ms `MotionTick` subscription remains the only
  motion timer. It exists only while at least one `MotionValue` is animating
  and disappears once all settle.
- `previous_visualizer_mode` is cleared from the same settle path, so the
  crossfade leaves no retained outgoing state.
- `MotionTransform` checks for identity translation/scale before touching
  `with_transformation`, so settled pages/cards/dialogs draw directly.
- Staggered cards and rows are functions of the existing page value; no
  per-card timer, state or heap allocation is introduced.
- `motion_settles_and_stops_the_animation_flag_and_handles_context_panels`
  verifies that the animation flag turns off after the longest transition and
  that reduced motion snaps every tracked value without keeping the timer on.
- No audio-callback work or unbounded particle system was added.

## Tests added or extended

- `motion_values_are_bounded_interruptible_and_eased` — scalar retargeting and
  bounded easing.
- `motion_transform_math_challenges_layout_and_scales_about_center` — transform
  composition around the layout centre, identity behaviour, card/list stagger
  bounds and settle values, Living Field ripple bounds and crossfade opacity
  split.
- `navigation_and_visualizer_changes_start_short_interruptible_transitions` —
  navigation page/nav motion, visualizer crossfade state, rapid re-switch
  retargeting, settings acknowledgement and reduced-motion snap.
- `motion_settles_and_stops_the_animation_flag_and_handles_context_panels` —
  dialog and lyrics motion start, settle after the emphasis duration, outgoing
  visualizer cleanup, timer flag off, and reduced-motion snapping.
- Existing track-menu, queue, favourite, Living Field grid/hash and atmosphere
  timer tests continue to cover their shared primitives.

## GUI validation

See [`docs/evidence/m35/README.md`](evidence/m35/README.md) for the recordings,
frame sheets, captured window sizes and explicit limits. Captures were made on
the CachyOS/KDE Plasma Wayland session with the GL renderer, an isolated
XDG config/data home and a synthetic multi-album demo library. Normal captures
use the 1186 × 764 client area; narrow captures use the 925 px minimum-width
window. The recorded sequences cover navigation and card stagger, living-field
playback, visualizer crossfades, dialog lift/scale, queue slide/scale, narrow
layout/navigation, and Reduce Motion settings plus Home.

## Remaining limits

- Native Windows and macOS runtimes were not available for visual motion
  validation; only the Linux build and in-process state/unit tests are claimed.
- Subjective easing quality and physical audio listening are manual concerns;
  the recordings prove the animations execute and blend in the real
  application, not that every observer will prefer the timing.
- Native OS dialogs/menus outside the Iced window remain unanimated.
- Opacity is still not a generic wrapper primitive; dialog/queue/card entrances
  use spatial transforms, while the visualizer crossfade blends explicit
  alpha-aware drawing.
- No new long-duration energy/thermal benchmark was captured in M35; the
  lifecycle is verified by the animation-state tests and by inspecting the
  real app, while the single-machine M34 CPU samples remain the only recorded
  performance numbers.
