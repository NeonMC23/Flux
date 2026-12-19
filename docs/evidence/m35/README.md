# M35 motion evidence

Captured on the CachyOS/KDE Plasma Wayland desktop with the GL renderer, an
isolated `XDG_CONFIG_HOME`/`XDG_DATA_HOME` profile and an 11-track synthetic
WAV library (nested Artist/Album folders, cover images, long names and a
45-second track used for the visualizer captures). The recordings are raw
screen captures from `gpu-screen-recorder` at 60 fps; still images are
Spectacle captures or extracted frames, not mockups.

Normal captures use the **1186 × 764 client area** at the default window size.
Narrow captures use the **925 px minimum-width window** (content captured at
924 × 764). The only desktop crop performed was to the Flux window; no motion
or layout pixels were retouched.

## Recordings

| File | Content |
|---|---|
| `navigation-cards.mp4` | 4.3 s, normal width. Home → Artists → Albums → Home while playing. Shows the page rise, sidebar destination indicator, staggered card entrance and the page-scroll reset when returning Home. |
| `living-field.mp4` | 3.9 s, normal width Home during Long Drift playback at 6% energy. The Living Field energy front travels through the fixed grid with warm highlights while the player footer runs Pixel Wave. |
| `visualizer-crossfade.mp4` | 3.1 s, normal width Settings scrolled to Visualizer, playing Long Drift. Ambient Orbs → Pixel Wave → Wave → Ambient Orbs; intermediate frames blend the outgoing and incoming renderers on the shared panel surface. |
| `dialog-motion.mp4` | 1.4 s, normal width Playlists. New Playlist opens the centred Create playlist dialog: backdrop fixed, card lifts and scales from 97.5% into place. |
| `queue-motion.mp4` | 2.6 s, normal width Playlists. Queue overlay opens and closes at the right edge; the panel slides/scales from the right while the backdrop stays fixed. |
| `narrow-navigation.mp4` | 4.2 s, narrow 924 × 764 client capture. Home → Artists → Albums → Home at the minimum width while playing, showing the 2-column responsive grids, truncated card text and lower transport layout. |

## Frame sheets and stills

| File | Content |
|---|---|
| `navigation-cards-frames.png` | Extracted frames from `navigation-cards.mp4` (before, entrance start frame 49, settling frame 54, settled frame 66). |
| `living-field-frames.png` | Three cropped Living Field frames at 0.4 s, 1.6 s and 2.8 s from `living-field.mp4`. |
| `visualizer-crossfade-frames.png` | Footer strips showing steady Ambient Orbs (frame 42), Orbs → Pixel Wave blend (frame 47), Pixel Wave (frame 60), Pixel Wave → Wave blend (frame 93), Wave (frame 100), Wave → Orbs blend (frame 143) and restored Orbs (frame 160). The blend frames are the evidence that both renderers are drawn together, not hard-cut. |
| `dialog-motion-frames.png` | Frames 38/40/43/50 from `dialog-motion.mp4`. |
| `queue-motion-frames.png` | Frames 39/41/44/55 from `queue-motion.mp4`. |
| `normal-home.png`, `normal-artists.png` | Full client-area stills from the normal-width capture. |
| `narrow-home.png`, `narrow-artists.png`, `narrow-albums.png` | Full client-area stills at the 925 px minimum width. |
| `narrow-layout-frames.png` | 2×2 montage of narrow Home, Artists, Albums and Reduce Motion Settings. |
| `reduced-motion-settings.png` | Settings at narrow width with Reduce motion enabled; footer reports that the waveform visualization is static. |
| `reduced-motion-home.png` | Home after navigating in Reduce Motion: page position snaps, Living Field reports `still`, and the footer visualizer area is removed. |

Reduced Motion was also verified in unit tests for every tracked motion value
(snap to 1.0, visualizer outgoing layer cleared, animation flag off, no
`MotionTick` subscription). The two stills show the persisted setting and the
resulting static Home surface in the real app; a separate slow-motion
comparison recording was not captured because the transitions are expected to
be instantaneous in that mode.

## What this evidence does and does not prove

It proves that the real Linux GUI renders the shared transforms, staggered
cards/lists, genuine two-layer visualizer crossfades, Living Field ripple,
dialog and contextual panel motion, narrow-width layout, and reduced-motion
end states. It does not establish subjective easing preference, physical audio
listening quality, screen-reader behaviour, native Windows/macOS rendering, or
a full battery/performance benchmark. Those limits are carried into
[`docs/m35-motion-system.md`](../../m35-motion-system.md).
