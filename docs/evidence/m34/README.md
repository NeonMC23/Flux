# M34 motion evidence

Captured on the CachyOS/Hyprland desktop with the GL renderer, an isolated
`XDG_CONFIG_HOME`/`XDG_DATA_HOME`, and a 950×1028 Flux window. The recordings are
screen captures (`wf-recorder`), not mockups.

| File | Content |
|---|---|
| `navigation-transition.mp4` | 2.4 s capture while moving from Albums to Tracks. The new page rises into place and the active sidebar destination fades its tint/indicator. |
| `navigation-frames.png` | Extracted frames from the navigation recording. |
| `living-field-playback.mp4` | 4.1 s capture of Home while playback starts. The Living Field transitions from ambient idle to a denser, brighter audio-responsive field; the readout moves from `ambient` through 3% and 6%. |
| `living-field-frames.png` | Extracted Living Field frames showing the idle/playing transition. |

The recordings prove that the animations run in the real application and that
the atmosphere responds to the running audio pipeline. They cannot establish
subjective easing quality, physical audio listening, screen-reader behavior or
native Windows/macOS rendering.

Reduced Motion was verified through the animation-state tests and by inspecting
the setting path; a separate reduced-motion recording was not captured.
