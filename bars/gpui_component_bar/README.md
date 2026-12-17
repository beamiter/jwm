# gpui_component_bar

`gpui_component_bar` is a `gpui-component` rewrite of the original `gpui_bar`.

## Features

- 9 workspace buttons with occupancy, selected, filled, and urgent states
- layout toggle plus 3 layout selection actions
- CPU, memory, and battery usage chips
- brightness and volume controls with left/right click actions
- screenshot launcher via jwm's built-in region capture (IPC `take_screenshot`)
- time display with seconds toggle
- monitor indicator and scale chip
- provider state, WM snapshots, and typed commands through `xbar_core::BarRuntime`
- nonblocking shared transport polling with bounded reconnect after WM restarts

## Build

```bash
cargo check
cargo run -- /path/to/shared-ring-buffer
```

## Framework compatibility

This bar pairs `gpui-component` 1.0 with `gpui` and `gpui_platform` 0.3.
The native platform enables X11 and Wayland. Check the shared header and
sidebar with [`gpui_bar`](../gpui_bar/README.md) and the default
[`gpui_kit_bar`](../gpui_kit_bar/README.md) when updating these dependencies.

Edit global theme colors through `Theme::update` so the rendered
background tokens and the Base theme projection stay synchronized. The bar's
startup background uses this path. All three GPUI bars use the
`ScrollEvent` / `on_scroll` API.
