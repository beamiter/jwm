# gpui_bar

The GPUI example status bar uses JWM's shared `xbar_core` runtime and sidebar
projection, with native X11 and Wayland backends.

## Standalone GPUI dependencies

This bar uses the published `gpui` and `gpui_platform` 0.3 crates with
both the X11 and Wayland backends enabled. It shares GPUI rendering code with
[`gpui_component_bar`](../gpui_component_bar/README.md) and the default
[`gpui_kit_bar`](../gpui_kit_bar/README.md).

Keep the transparency probe on the framework's graphics stack. The current
versions are `wgpu 31.0.1`, `x11rb 0.13.2` and `pollster 0.4`.

## Build and verify

From the repository root, with the Linux GUI development libraries installed:

```bash
cargo check --manifest-path bars/gpui_bar/Cargo.toml --all-targets
cargo build --manifest-path bars/gpui_bar/Cargo.toml --release
```

An existing local `Cargo.lock` is refreshed by the first command. This example
bar keeps its lockfile local, so use an unlocked check after changing the
manifest before resuming `--locked` builds. Clearing the shared Cargo cache is
unnecessary. The first build still downloads GPUI's registry dependencies;
subsequent builds reuse Cargo's cache.

Inspect the resolved dependency graph with:

```bash
cargo metadata --manifest-path bars/gpui_bar/Cargo.toml --format-version 1
cargo tree --manifest-path bars/gpui_bar/Cargo.toml --duplicates
```

The native-bars CI workflow checks formatting, compiles all targets and rejects
any resolved dependency sourced from the Zed monorepo. It checks all three GPUI
bars. When upgrading, verify that each resolves a single compatible framework
and platform pair.

CI also launches all three bars in isolated Xvfb and headless Sway sessions;
it checks an X11 mapping and a Wayland buffer commit on the bar's own surface.
Those software-rendered startup checks do not cover physical display output,
input, four-edge resizing, or composited transparency.
