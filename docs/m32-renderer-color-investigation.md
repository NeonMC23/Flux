# M32 — CachyOS colour-shift investigation

## Symptom

After moving the development environment to CachyOS/Hyprland, Flux appeared
substantially lighter, paler and more pink than its configured tokens. Dark
surfaces looked grey-violet, the Flux Pink accent looked pastel, and artwork
lost saturation. The project README, theme settings and design tokens were not
changed by the move.

## Method

1. Read the persisted settings. The real user settings file contained
   `"accent": "amber"` and no explicit surface preset, while isolated sessions
   used the default Flux palette and pink accent.
2. Captured the running window with `grim` and sampled exact pixels.
3. Displayed a reference PNG containing `#0c0a10`, `#121016` and `#f6f1f8`
   through an X11 viewer and captured it with the same `grim` invocation. The
   reference rendered exactly, proving the capture path and monitor profile were
   not lifting colours.
4. Compared the Flux window against the configured token values.
5. Repeated the launch with explicit wgpu backends and adapters.
6. Compared a Wayland-native OpenGL application (kitty) with a known background.

## Measurements

The Flux theme tokens and the observed captured values:

| Surface | Token | Expected RGB | Captured with default Vulkan | Captured with GL |
|---|---|---|---|---|
| App background | `#0c0a10` | 12, 10, 16 | 60, 54, 70 | 12, 10, 16 |
| Sidebar/player | `#121016` | 18, 16, 22 | 74, 70, 82 | 18, 16, 22 |
| Card surface | `#18151e` | 24, 21, 30 | 85, 80, 95 | 24, 21, 30 |
| Flux Pink accent | `#ff66cc` | 255, 102, 204 | 255, 169, 231 | 255, 102, 204 |
| Embedded artwork fixture | `#fe65cb` | 254, 101, 203 | 255, 169, 231 | 254, 101, 203 |

The reference PNG rendered `#0c0a10` exactly through the same capture path.
Kitty with `background=#0c0a10` rendered `#141216` at the sampled point (a
close GL/terminal result), while Flux consistently showed the lifted values.

## Root cause

The transformation is the sRGB encoding of values that were already sRGB
encoded. Taking the expected background components as linear values:

- `12/255 = 0.047` encoded to sRGB is approximately `0.24 = 61`;
- `10/255 = 0.039` is approximately `0.22 = 56`;
- `16/255 = 0.063` is approximately `0.28 = 71`.

The captured `60, 54, 70` matches that double encoding almost exactly. The
accent behaves the same way: `0.4` linear encodes to `0.665 = 169` and `0.8`
linear encodes to `0.906 = 231`, producing the captured `255, 169, 231`.

This is not a theme-initialisation, persistence, token or OS appearance-setting
bug. It is a renderer/surface colour-space mismatch on the wgpu Vulkan Wayland
path on this Mesa/Hyprland combination. The OpenGL backend preserves the
tokens exactly.

Additional checks:

- `WGPU_BACKEND=vulkan` reproduced the shift on both the default adapter and an
  explicitly selected Intel adapter.
- `WGPU_BACKEND=gl` reproduced the token values exactly.
- `WGPU_BACKEND=gl,vulkan` still selected the Vulkan adapter, so a comma list
  is not a priority order.
- The monitor reports `srgb`, `XRGB8888`, no HDR and scale 1.

## Correction

On Linux Wayland, the GUI now requests the GL backend before Iced/wgpu starts
when no renderer choice has already been made. Precedence:

1. `WGPU_BACKEND` — wgpu's native variable always wins.
2. `FLUX_RENDERER=gl|vulkan|auto` — product-level override.
3. Unset/auto on Wayland — GL.
4. Unset/auto elsewhere — wgpu default.

The override is applied at the very start of `main`, before any Iced worker
thread exists. The policy is a pure function covered by unit tests.

A failed GL initialisation would prevent launch; distributions without a usable
EGL/GLES stack can set `FLUX_RENDERER=vulkan`. This trade-off is documented
rather than hidden.

## Limitations

- The workaround is based on measurements on this Intel/Mesa 26.3/Hyprland
  environment. It was not validated on NVIDIA Wayland, KDE, GNOME or X11.
- Forcing GL is a pragmatic correction until the wgpu/Mesa/compositor surface
  colour-space path is fixed. It does not alter the theme tokens.
- Interactive visual validation was performed at 950×510, 950×1028 and
  1908×1028 window sizes on one monitor. Multi-monitor mixed-scale and HDR
  validation remain outstanding.
