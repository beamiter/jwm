# Status bars

JWM can spawn a status bar named in `config_*.toml` (`status_bar.name`). All bar
crates live under this directory and share protocol helpers from `xbar_core`.
Bars support the top, bottom, left and right output edges. The complete
configuration, interaction and geometry contract is in
[Four-edge bars](../docs/bars-four-edges.md).

## Official bar

**[`winit_softbuffer_bar`](winit_softbuffer_bar/)** is the JWM default.
It uses Winit, Cairo/Pango and Softbuffer software presentation. The previous
[`relm_bar`](relm_bar/) remains available; Relm4 builds require GTK 4.14 or newer
and libadwaita development files. The independent `jwm-shell`
process owns the shared left, right and bottom panels.

```bash
bash scripts/bootstrap_deps.sh
scripts/install-jwm.sh --bar winit_softbuffer_bar
```

A plain reinstall preserves the existing `status_bar.name`; explicit `--bar`
updates both JWM configuration files. `JWM_BAR_NAME` selects the installer
default and explicit `--bar` takes precedence.

On X11 the rounded header needs a compositing manager and a window that
preserves alpha. Without either, Cairo bars paint the theme background to
the edges unless they have a wallpaper sample. Setting `background_opacity`
to `1.0` keeps the corners transparent on an alpha-capable window.

Run `scripts/test-bar-corners-x11.sh` after building the official bar, or
pass paths to other built Cairo bars. The test uses `xvfb-run` and
`python3-xlib` to check all four corners with and without a compositor
selection on an X server that listens only on a Linux abstract socket.

### Optional Xilem bar

`xilem_bar` follows JWM's live `behavior.blur_status_bar`: `false` gives a
clear background, while `true` enables compositor blur with a 55% tint. An
explicit `background_opacity` in `~/.config/xbar/config.toml` overrides the tint.
Text and workspace controls retain their own opacity. Without a compositor or
verified native alpha, the bar keeps a solid fallback. The alpha probe uses
Masonry's WGPU version and adapter selection. Vulkan's `Opaque` capability is
checked against a real presented ARGB pixel; drivers that retain alpha can keep
GPU acceleration. If that check fails, it probes GLES and selects it for both
stages when native ARGB is verified. Explicit `WGPU_BACKEND` choices remain
authoritative. Startup logs record both probe and renderer adapters. Verify the
X11 pixels and live blur toggle with
`python3 scripts/test-xilem-background.py` after building the binaries.

### Optional Tauri bars

`tauri_leptos_bar` remains available as a Tauri/WebKit window with a Leptos
frontend. Its Linux builds require WebKitGTK **2.52.6 or newer** (the
`webkit2gtk-4.1` API), Trunk, the `wasm32-unknown-unknown` Rust target and Tauri CLI 2:

```bash
bash scripts/bootstrap_deps.sh --with-tauri
rustup target add wasm32-unknown-unknown
cargo install trunk --version 0.22.1 --locked
cargo install tauri-cli --version 2.12.4 --locked
scripts/install-jwm.sh --bar tauri_leptos_bar
```

All six `tauri_*_bar` hosts enforce this minimum in `build.rs`, including direct
Cargo and Tauri CLI builds. The installer and `build-leptos-bar.sh` check it
before building the frontend. The check uses the SDK selected by `pkg-config`;
set `PKG_CONFIG_PATH` for a private SDK. A private runtime alone does not supply
development metadata or bypass the minimum. Older or missing SDKs stop the
build with the required and detected versions. See the
[WebKitGTK fix and SDK notes](../vendor/webkitgtk/README.md).

On NVIDIA X11 sessions, JWM launches Tauri bars with
`WEBKIT_DMABUF_RENDERER_FORCE_SHM=1` by default. This retains WebKit's
accelerated compositor but transfers frames through shared memory, avoiding
blank bars when the GBM allocator fails with
`DRM_IOCTL_MODE_CREATE_DUMB: Permission denied` (for example, with NVIDIA DRM
KMS disabled). Native Wayland and other bar toolkits keep their existing
transport. Explicit `WEBKIT_DMABUF_RENDERER_FORCE_SHM`,
`WEBKIT_DISABLE_DMABUF_RENDERER` and `WEBKIT_DISABLE_COMPOSITING_MODE` choices
take precedence, including `0` and empty values.
For module checks, persistent activation and reboot verification, see
[NVIDIA DRM KMS troubleshooting](../README.md#nvidia-drm-kms-and-blank-tauri-bars).

### Shared three-panel desktop shell

Every selected frontend can keep its own top bar while JWM supervises one
independent `jwm-shell` process for the left, right and bottom panels. The host
is installed with JWM and enabled by default. In `[desktop_shell]`, choose
`always`, `hover` or `disabled` per edge, or set `enabled = false` to turn it off.
All three edges default to auto-hide (`hover`). **Super+Shift+B**
switches enabled edges between auto-hide and pinned mode and saves the choice;
disabled edges stay disabled. Existing explicit per-edge preferences survive
upgrades.

Horizontal headers follow the `tao_glow_bar` layout while retaining each
frontend's toolkit. The header reserves tags **1–9** in numeric order. Empty
tags have a translucent outline, occupied tags have a solid tint, and selected
tags stay highlighted. Hold **Alt** and drag a window with the left mouse button
onto a tag to send it there without switching views. A tag on another unlocked
output also moves the window to that output. Build the bar and JWM together so
the bar can report its button positions to the window manager.
See [shared desktop shell](../docs/shared-desktop-shell.md) for the protocol,
configuration precedence, diagnostics and rollback, and the
[frontend coverage record](../docs/shared-shell-coverage.json) for actual
validation status. Native Wayland has a separate acceptance gate.

The old `tao_glow_bar` companion mode remains available for standalone use;
when JWM owns the shared shell it suppresses private companions.

## Example bars

Every other crate in this directory is an **example** or experiment (toolkit
coverage, web frontends, alternate presenters). They remain in-tree so
contributors can compare implementations, but they are not the product default
and are not required for a SOTA daily-drive install.

Use `-b <name>` only when you intentionally want an example bar.

## Shell Hub

Whatever bar you run, the Shell Hub entry should open the same built-in control
center documented in [docs/control-center.md](../docs/control-center.md).

The Hub's **Sound & Display** section includes saved controls for the current
screen's bar edge, all-screen thickness and margins. Edge and thickness changes
restart the affected bar processes; margin changes reposition them. These
controls preserve unrelated configuration settings and comments.

## Placement and thickness

Edit the active JWM configuration, normally
`~/.config/jwm/config_x11.toml` or `~/.config/jwm/config_wayland.toml`:

```toml
[appearance]
status_bar_height = 48 # Physical thickness: height at top/bottom, width at left/right
status_bar_padding = 4

[status_bar]
name = "relm_bar"
show_bar = true
position = "top" # top, bottom, left, right

[[status_bar.monitors]]
monitor = 0
position = "left"

[[status_bar.monitors]]
monitor = 1
position = "bottom"
```

Monitor IDs come from `jwm-tool msg get_monitors`. A monitor without an override
uses `status_bar.position`; old configurations with no position keep the top
edge. Thickness defaults to **42 physical pixels** for JWM-managed bars. The
historical `status_bar_height` key also controls sidebar width. The WM reserves
the matching strip on each output and supplies the effective edge/thickness to
its bar process, including on scaled or very small outputs.

For a bar launched independently, `~/.config/xbar/config.toml` uses logical
units instead:

```toml
[presentation]
position = "right"
thickness = 42.0 # Alias for the existing bar_height key; logical pixels
```

Use either `thickness` or `bar_height`, not both. Managed launch values
`JWM_BAR_POSITION` and `JWM_BAR_THICKNESS` override these standalone settings.
`XBAR_POSITION=left` is a one-process standalone edge override.
See the [unit and precedence table](../docs/bars-four-edges.md#units-and-precedence)
before changing size on a scaled output.

Hide or restore pills from
`~/.config/xbar/config.toml` (`[presentation.visibility]`,
`presentation.shell_routes`). The monitor index pill is off unless you turn
it on.

## Sidebar interaction

Sidebars keep glyphs and window thumbnails upright. The shared Scene stacks
clock components and short readings, protects the active workspace and key
status controls, and condenses long content. Workspace `+N` controls and mouse
wheel navigation keep omitted workspaces reachable. Dock magnification follows
the bar's main axis while click targets remain fixed; actionable Dock `+N`
restores the most recent locally omitted window.

GTK/Relm and HTML bars retain overflowing control groups in native or DOM
scrollers. GTK controls support native focus and tooltips. The common HTML
adapter adds visible keyboard focus, Enter/Space activation, arrow navigation
along the displayed axis, and Home/End. Its single Tab entry prefers the
active workspace; focused controls scroll into view. Escape closes the layout
selector. PageUp/PageDown and +/− adjust focused volume/brightness controls
using their existing step sizes.
The [interaction guide](../docs/bars-four-edges.md#interaction-and-overflow)
distinguishes these adapters from the shared Scene's pointer controls.

The Dioxus and six Tauri frontends also share overflow edge cues and focus
repair when controls appear or disappear. A scrolling gesture stays with its
initial scroller until 250 ms of inactivity; moving content cannot steal it
and accidentally change a setting. Precision volume/brightness input
accumulates to 16 logical pixels or one line, with one adjustment per event.
Horizontal and pinch gestures leave those settings alone.

## Wheel and touchpad input

The Cairo/Tao/Winit, egui, GTK/Relm, Iced, Xilem and all three GPUI
adapters share scroll accumulation, units and control ownership. Native
gesture phases are retained where the toolkit exposes them; egui, Iced and
Xilem use the idle boundary where their widget API has no scroll phase.
One ordinary mouse-wheel notch performs one existing action. Precision
scrolling accumulates to **40 logical pixels**
or one fractional-line unit before changing workspace, layout or Shell Hub
page; the rest of that gesture cannot trigger more navigation. Volume and
brightness accumulate to **16 logical pixels** or one line per adjustment and
can repeat as the finger moves. Large packets never queue an action backlog.

Physical pixel packets are converted at the output's scale factor. Explicit
gesture boundaries take precedence; streams without them, including X11
fractional lines, start a new gesture after **250 ms** of inactivity. Partial
distance does not carry across controls, axes, direction changes or bar edges.
Workspace cells share one navigation gesture: changing the active cell during
a redraw, or crossing into another workspace cell, cannot rearm its momentum.
Changing controls discards unfinished distance. Explicit end/cancel events
fence remaining momentum.
The Cairo presenters also cancel pressed controls and fence interrupted
scrolls on focus loss, while keeping the cursor usable for a new stationary
click; egui and Iced cancel their shared scroll state on focus loss too.

Top/bottom bars also accept a predominantly horizontal gesture; left/right
bars ignore predominantly horizontal input and its small vertical jitter.
Vertical wheel input works on all four edges. The shared Cairo X11 button
translator also recognizes horizontal wheel buttons 6/7 and ignores all wheel
releases. GTK and GPUI already supply logical pixels; Iced and Xilem's physical
pixel events are divided by the output/event scale exactly once. GTK's
positive-down scroll convention is converted at its adapter boundary.
Zero-motion and cancelled packets never change brightness or volume. All
scrollable toolkit controls consume subthreshold events too, so a parent
scroll container cannot move while its child is accumulating an adjustment.

Tune native sensitivity in the bar's `~/.config/xbar/config.toml` (or its
`XBAR_CONFIG` override):

```toml
[presentation.scroll]
navigation_pixels = 40.0
adjustment_pixels = 16.0
idle_ms = 250
```

Distances must be finite and positive; `idle_ms` accepts 1–10000. Defaults
preserve existing behavior. The shared HTML adapter also receives the
adjustment threshold and idle time; HTML workspace strips continue scrolling
their content continuously. This is **xbar configuration**, separate from
JWM's own input-device and system-panel configuration.

## Package boundaries and checks

The 23 non-Tauri bar packages are independent of the root Cargo workspace so
their GUI dependency graphs stay separate. Fifteen consume the shared Scene.
The other eight use GTK/Relm, GPUI, GPUI Component, GPUI Kit, Iced, Xilem or
Dioxus. The six Tauri frontend applications share `xbar_tauri`, whose explicit
`[workspace]` boundary allows it to be checked independently too.

The three GPUI bars share header, sidebar and transparency code.
[`gpui_bar`](gpui_bar/README.md) uses GPUI directly,
[`gpui_component_bar`](gpui_component_bar/README.md) adds GPUI Component,
and [`gpui_kit_bar`](gpui_kit_bar/README.md) uses the `gpui-kit` crate for
the framework, platform, components and assets. The native-bars workflow
checks all targets and verifies that GPUI dependencies come from the registry.

Run these commands from the repository root:

```bash
cargo check --manifest-path bars/tao_glow_bar/Cargo.toml
cargo check --manifest-path crates/xbar_core/crates/xbar_tauri/Cargo.toml
cargo test -p xbar_core --all-features
cargo run -p xbar_core --features render-cairo --example render_four_edges -- /tmp/jwm-bar-previews
```

The final command renders the actual Cairo/Pango scene at all four edges in
dark/light themes and at 1×/2×, with a PNG and matching scene JSON for each case.
It needs no live WM or display server. The full
[validation matrix](../docs/bars-four-edges.md#validation) separates package
checks, automated geometry/interaction tests and native visual smoke tests.

## Wallpaper-aware workspace tags

`[presentation] tag_contrast = "auto"` (the default) selects a tag-only light or
dark material from the WM's monitor wallpaper luminance. Missing samples fall
back to the theme. `"theme"` ignores the wallpaper; `"dark"` and `"light"` pin the
tag material. These options are read at startup, like the other bar config.
Live WM wallpaper samples and runtime theme changes update the palette.

The horizontal header uses `TagPalette::for_header` to give empty tags a
translucent fill, a thin outline and a readable number. On a clear Xilem
surface the wallpaper determines the digit and outline colors. Occupied tags
have a stronger fill and a small bottom dash. The dash follows actual
occupancy and remains visible on selected, urgent and hovered tags.
Scene renderers preserve the original icon box and use actual glyph metrics to
show the dash only when the pill has 12px of vertical clearance beyond the
measured glyph height. Oversized fonts or very short pills keep their original
text placement and rely on the stronger occupied surface instead.
Selected tags keep the shared selection color. Urgent tags take
precedence. Text and borders come from that same policy. Wallpaper adaptation
controls tag paint; normal shared layout and input policy still determine
geometry, hit targets and actions.

JWM measures the wallpaper layer after wallpaper/astronomy drawing and before
any client or overlay. It reads one center scanline per monitor (at most 16,384
RGBA pixels, 65,536 bytes) and averages 12 evenly spaced CPU samples in linear
luminance. Static results are cached until source/geometry changes; animated
wallpaper is sampled at most once per second on existing frames. The read is
synchronous, so GPU timing still needs live validation. Only the small versioned
luminance statistic crosses shared memory; no pixel row leaves the compositor.
A partial repair never reads retained pixels: an initial/invalidated probe may
request one full scene repair. EMA smoothing and a 38/54 hysteresis band around
the 46/255 policy threshold prevent rapid light/dark flips.

The base neutral palette uses 94% alpha. Numerical tests establish at least
4.5:1 foreground contrast for that palette across RGB extremes under both
encoded-sRGB and linear-light alpha blending. The translucent empty header
buttons depend on the actual backdrop and are outside that guarantee.

### Frontend paths

- Scene consumers (egui; tao/winit/x11rb/xcb pixel, softbuffer, Glow and WGPU
  variants) use the shared Scene palette through their existing renderers.
- GTK and Relm use the shared `xbar_gtk` widget styling.
- GPUI, GPUI Component and GPUI Kit share `gpui_header.rs`. Iced and
  Xilem paint the same Scene through their own toolkit adapters. Each reports
  the actual tag hit boxes after layout, including visible empty buttons.
- Dioxus emits tag-scoped CSS from the shared Rust palette on each snapshot.
- Tauri React, Solid, Svelte, Vue, Leptos and Yew receive tag-scoped CSS from
  `xbar_tauri`. The bridge refreshes it when theme or monitor wallpaper palette
  changes and reinstalls it on frontend-ready replay. No JavaScript luminance
  or contrast formula is maintained. Legacy CSS remains as a startup/error
  fallback until the bridge stylesheet is installed; it is not wallpaper-aware.

CSS overrides are restricted to workspace buttons inside `.buttons-container`.
They suppress old tag opacity/press overlays that would defeat the shared
contrast colors, leaving the rest of the page and backdrop alone. A missing WM
sample uses theme fallback, rather than guessing from the local display. Negative
or off-canvas monitor coordinates and wallpaper sample rows above 16,384 pixels
also use this fallback; their producer sampling path is not adaptive.

### Checking tag placement and drag behavior

Run `scripts/test-sparse-header.py` on a private Xvfb display. It opens windows
on tags 1, 3 and 8, checks all nine buttons, tests clicks and wheel navigation,
then drags a tiled window to empty tag 9 and a floating window to occupied tag
8. It verifies that views stay put and the floating rectangle survives.

```bash
python3 scripts/test-sparse-header.py --backend xcb --bar gtk_bar \
  --bin-dir /usr/local/bin --shell-bin /usr/local/bin/jwm-shell \
  --bar-bin "$HOME/.cargo/bin/gtk_bar"
```

For a private WebKit launcher pass the launcher as `--bar-bin` and its binary
under `$WEBKIT_INSTALL_PREFIX/libexec/jwm/` as `--bar-payload`. The test checks
the hash of the running process. `scripts/test_bar_header_frontends.mjs` also
checks each Tauri production bundle at three viewport widths. Set
`BAR_FRONTENDS_DIR` to test a staged copy of the `bars/` directory.

### Validation limits

Shared palette tests cover the numerical contrast policy independently of any
GUI. The four-edge refactor checked the 22 non-Tauri bar packages present at
the time and the standalone Tauri bridge. The bridge also passes 13 library
tests; Leptos and Yew pass Rust checks for `wasm32-unknown-unknown`. React, Solid,
Svelte and Vue production builds pass. The layout browser regression uses each
of the seven HTML frontends' real stylesheet and exercises four edges, three
viewport sizes, keyboard interaction, transformed/scrolling Dock geometry and
fixed Dioxus allocations. A separate 16-case suite loads the actual built
React/Solid/Svelte/Vue applications on all four edges in Chromium, with a mock
Tauri host, and verifies readiness, keyboard actions and scrolling Dock
geometry. Native X11 smoke tests cover `tao_glow_bar` on all four edges and GTK
on all four edges at 1×/2×.

This coverage does not establish visual parity for every experimental toolkit
or behavior on physical Wayland outputs. Actual font availability, compositor
materials, native hover/press styling and WebKit rendering still depend on the
desktop environment. The experimental Iced adapter has no explicit bar keyboard
traversal, and Xilem's in-window tooltips can clip within a narrow sidebar.
JWM's native minimized-window previews follow the inward-facing edge placement.
The default is `winit_softbuffer_bar`.

Fresh source installs create `~/.config/xbar/config.toml` with
`ui_theme = "inherit"` only when no conventional config, explicit `XBAR_CONFIG`,
or legacy Xilem saved theme exists. Existing configs, symlinks, comments and
explicit light/dark/named overrides remain untouched. To opt an existing config
into desktop theme inheritance, add the top-level `ui_theme = "inherit"` yourself;
`ui_theme = "standalone"` keeps its local palette.
