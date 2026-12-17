# gpui_kit_bar

JWM's default status bar is built with `gpui-kit` 1.0. Kit supplies GPUI,
the native X11 and Wayland backends, component theme, assets and window root.
The horizontal `StatusBar` hosts JWM's shared desktop header. Left and right
bars use the shared upright sidebar and minimized-window dock.

## Run

From this directory, use the local Rust 1.100 toolchain.

```bash
cargo run
XBAR_POSITION=left cargo run
cargo run -- /path/to/jwm-shared-ring
```

Without a shared ring, the bar shows local metrics and the clock. JWM passes
the ring path when launching the bar and manages placement. In a native JWM Wayland session the bar uses a
layer surface with the `gpui_kit_bar` namespace. JWM reserves its workspace
area. Standalone Wayland previews use an ordinary window. Configuration
comes from `~/.config/xbar/config.toml` or `XBAR_CONFIG`.

To build and select this bar from the repository root, run
`scripts/install-jwm.sh --bar gpui_kit_bar`.
The installer updates the selected bar in the JWM configuration.

## Check

```bash
cargo fmt -- --check
cargo test --locked --all-targets
cargo build --locked
bash ../test-gpui-startup.sh target/debug/gpui_kit_bar
```

The startup check uses private Xvfb and headless Sway sessions. It needs
`xvfb-run`, `xauth`, `xdotool`, `sway`, `wayland-info` and Mesa drivers.

If Xvfb displays a black bar with Mesa software Vulkan, select software
OpenGL for that X11 session. For example, inside the test display, run

```bash
env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET LIBGL_ALWAYS_SOFTWARE=1 VK_ICD_FILENAMES=/dev/null cargo run
```

For JWM interaction checks, see the [shared shell tests](../../docs/shared-shell-validation.md).
