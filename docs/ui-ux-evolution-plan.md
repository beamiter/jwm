# JWM UI/UX Evolution Plan: Surpassing macOS & ChromeOS

This document audits JWM's current UI/UX stack against **macOS** (Sequoia /
Tahoe Liquid Glass, Control Center, Spotlight, Mission Control, Dock) and
**ChromeOS** (Material You Dynamic Color, Quick Settings, Overview/Desks,
Shelf), and defines an incremental, component-first engineering roadmap that
preserves JWM's architecture rules ([`docs/architecture.md`](architecture.md))
and validation gates ([`CONTRIBUTING.md`](../CONTRIBUTING.md#ui-changes)).

## 1. Honest Baseline: Where JWM Already Leads vs. Where It Trails

### Areas where JWM already matches or surpasses macOS / ChromeOS

| Capability | Existing JWM foundation | Why it is already strong |
| --- | --- | --- |
| **Optical glass material** | `src/backend/compositor_common/ui_theme.rs` + X11/Wayland GLES shaders | Superellipse continuous corners (`n ≈ 4.2`), beveled edge refraction, interior thickness parallax, Fresnel-weighted rim, real specular glint, linear-sRGB/FP16 HDR tail, and automated WCAG 4.5:1 contrast matrix over black and white backdrops. |
| **Dynamic-Island panel docking** | `src/backend/compositor_common/dynamic_island.rs` | OSD, toasts, and modal system cards spring out of the active monitor's bar with substepped critically damped physics and reduced-motion bypass. |
| **Keyboard-first unified search** | `src/jwm/features/system_ui/launcher_results.rs` | Bilingual search (`apps:`, `/`, `settings:`, `sessions:`, `scenes:`), frecency ranking, arithmetic + unit conversion (including Chinese units), numbered `Ctrl+1..9` activation, and identity-stable refresh. |
| **Desktop effects & wallpapers** | `prism.rs`, `expose.rs`, `genie.rs`, `wobbly.rs`, `dynamic_wallpaper.rs`, `animated_wallpaper.rs` | 3D overview prism with floor mirror + skydome, genie minimize, 24-hour HEIC dynamic desktop, real-time astronomy/solar-system wallpapers, and opt-in visual extensions. |
| **AI & cross-device ecosystem** | `eva/`, `src/remote/`, `crates/jwm_knowledge/`, `crates/xbar_core/src/agent_summary.rs` | Built-in local voice assistant, zero-trust desktop/phone browser remote, local knowledge engine, and live terminal Agent session tracking — primitives neither macOS nor ChromeOS unify at the compositor layer. |

### Concrete gaps relative to macOS & ChromeOS (verified in tree)

1. **Modal panel layout at the start of the roadmap (`system_ui_panel.rs`, `panel_text.rs`)**:
   - Shell Hub / Control Center, Launcher, Clipboard, Notifications and Calendar originally shared one vertical list layout.
   - macOS Control Center and ChromeOS Quick Settings organize frequent toggles into spatial **2D Bento tiles** (2×2 connectivity pills, rich media artwork card, capsule sliders) and give Spotlight/Clipboard a **dual-pane live preview** (originally only Wallpaper had `side_preview`).
2. **Asymmetric modal motion (`dynamic_island.rs`, X11/Wayland `render.rs`)**:
   - Opening a modal panel springs out of the status bar, but closing it is instant (`system_ui_island.close()` clears state immediately), creating an abrupt visual pop-out compared to macOS/ChromeOS symmetric retract/scale-out motion.
3. **Wallpaper-adaptive accent stopped at compositor borders (`ui_theme.rs`, `ipc_handler.rs`)**:
   - `wallpaper_colors.rs` already extracts dominant and secondary accents into `behavior.border_color_focused` / `border_gradient_color_a`, and compositor panels read `ui.panel_accent(self.border_gradient_color_a)`.
   - However, `UiPalette::semantic_tokens()` and `get_ui_theme` still passed a hardcoded `[0.08, 0.43, 0.94, 1.0]` fallback and omitted the live accent from `config_revision`, leaving `jwm-shell`, top bars (`relm_bar`, GTK, Cairo), and native apps (`jwm-notes`, `jwm-image-viewer`) out of sync with wallpaper accent changes.
4. **Dock interaction polish & ambient live activities (`xbar_core`, `jwm_shell/edge_painter.rs`)**:
   - The bottom Dock originally used uniform static icons. Phases C1 and C5 add pointer proximity, spring settling and window-state indicators.
   - High-signal live states (recording timer, waiting/running Agent sessions, Eva voice state, active phone/desktop remote session, media playback, DND/Caffeine) are scattered across separate pills instead of one priority-ranked **Desktop Dynamic Island Live Activity** surface.
5. **Pointer multitasking ergonomics (`expose.rs`, `tags_grid.rs`, `window_animation.rs`)**:
   - Tiled layout reflows snap rather than spring-interpolating between geometries.
   - Pointer users originally lacked morphing snap previews and direct drag-to-workspace in Exposé. Phases C3 and C4 address these interactions.

---

## 2. Four-Pillar Evolution Architecture

All changes follow the shared-component ownership boundary:
- **Compositor-shared math & geometry**: `src/backend/compositor_common/` (pure Rust, no GL/X11/Wayland imports; identical behavior across `x11rb`, `xcb`, `wayland-udev`, and nested backends).
- **Shell-shared tokens, controls & models**: `crates/xbar_core/src/` (toolkit-independent; consumed by `jwm_shell`, `relm_bar`, `tao_glow_bar`, and native apps).
- **Toolkit renderers**: `crates/jwm_shell/`, `crates/jwm_content_ui/`, `crates/jwm_apps/`, and `bars/` remain thin presentation adapters over shared models.

```mermaid
flowchart TD
    WP["Wallpaper / 24h HEIC\n(wallpaper_colors.rs)"] --> Theme["UiPalette + Live Accent\n(ui_theme.rs + get_ui_theme)"]
    Theme --> Comp["Compositor Panels & Motion\n(dynamic_island.rs + system_ui_panel.rs)"]
    Theme --> Core["xbar_core Shared Layer\n(shell_palette + components + live_activity)"]
    Core --> Shell["jwm-shell Edge Panels & Dock\n(edge_painter.rs + native_wayland.rs)"]
    Core --> Bars["29 Status Bars\n(relm_bar / tao_glow_bar / ...)"]
    Theme --> Apps["Built-in Apps\n(jwm_content_ui GTK4 + jwm_apps Cairo)"]
```

### Pillar A — Modular Glass Bento Control Center & Dual-Pane System Panels
- **Phase A1 (Foundational Geometry — Landed in this cycle)**:
  - Add pure, deterministic `BentoGridLayout` / `BentoTileSpan` and `DualPaneLayout` geometry resolvers to `crates/xbar_core/src/components.rs`, keeping X11, Wayland, `jwm-shell`, and bar frontends pixel-identical.
- **Phase A2 (Bento Control Center)**:
  - The [Shell Hub](control-center.md) places shortcuts and session actions beside a two-column grid of quick settings, system readings, sound and display controls. It uses `DualPaneLayout` and `BentoGridLayout` on both compositors. The complete scrolling list stays available when controls cannot fit.
  - Keyboard navigation, pointer targets and hover use the same tile rectangles. Volume and brightness span both columns. The selection animates across columns and snaps into place with reduced motion.
  - [Now playing](media-controls.md#now-playing-in-control-center) uses local MPRIS artwork, playback controls, track position and seeking. Cover decoding runs on the existing bounded worker pool.
- **Phase A3 (Dual-Pane Rich Previews — Launcher and Clipboard)**:
  - Live hex/RGB(A) color-swatch previews now render natively on visible Clipboard History rows on both X11 and Wayland (`clipboard::parse_color_literal` + `SystemUiState::clipboard_color_swatches`), and Theme picker swatches now reflect live wallpaper/configured accents.
  - Ranked [Launcher](launcher.md) and [Clipboard](clipboard.md) results now use `DualPaneLayout` on wide displays. The selected row supplies app and window metadata, settings and scene details, agent status, multiline excerpts, color values or a shared in-memory PNG thumbnail. A narrow or short viewport, empty selection, confirmation or lock keeps a single column.
  - Both compositors share text budgets, clipping and hit geometry. Selection changes update the detail textures separately from the result list. The read-only pane never activates a row.
  - [Notification Center](notifications.md#notification-center) now shares the two-pane layout. Recent cards can group by sender, expand one stack, invoke an action or dismiss one sender’s notifications after confirmation. Search still covers every individual message. Compact layouts retain the linear list.
  - Launcher previews now use live compositor textures for windows on active, unlocked workspaces and retained images for minimized windows when available. The calculator shares this pane for ordered arithmetic steps and unit equivalents. Only the primary result copies a value.

- **Nested Wayland system panels**:
  - [Windowed hosts](shared-desktop-shell.md#system-panels-in-nested-wayland-sessions) now submit launcher, calculator, Control Center, Appearance and notification panels through the same Smithay scene. They reuse the shared control and text layout, retain live launcher previews and respect reduced motion.
  - Pointer targets become active on host submission. Input ownership spans the press and release, including dismissal. A session lock still takes precedence over panel content and client surfaces.
  - [Glass and motion](shared-desktop-shell.md#glass-and-motion) use a reduced GPU backdrop built from desktop elements in scene order. Two separable blur passes soften the background. The rounded card samples it beneath the material, text and controls. The pointer and the panel never enter the backdrop.
  - A stationary desktop reuses its blurred textures. Closing a panel releases them and retracts a freshly drawn empty shell. Changes within a search keep the panel in place. Geometry, theme overrides and the reduced-motion path remain shared by both nested hosts.

### Pillar B — Adaptive Dynamic Color & Cross-Toolkit Visual Cohesion
- **Phase B1 (Live Accent Pipeline — Landed in this cycle)**:
  - Resolve `UiPalette::semantic_tokens_with_accent()` and `get_ui_theme` against the live configured/wallpaper-extracted accent (`border_gradient_color_a` / `border_color_focused`) with contrast-aware saturation/luminance bounds, and include the active accent in `config_revision` so `ThemeWatcher` in `jwm-shell`, bars, and native apps updates live without restart.
- **Phase B2 (Auto-Synced GTK4 Theme Bridge & 24h Dynamic Accent Cadence Landed)**:
  - Added `crates/jwm_content_ui/src/theme_bridge.rs` (`DesktopAppearance` parser, non-blocking Unix-socket `sync_display_from_jwm`, GTK 4.0 CSS generator, density/reduced-motion classes, and per-display provider hot-swap below `STYLE_PROVIDER_PRIORITY_USER`) and hooked it into `jwm_content_ui::install_styles` so Files, Knowledge, Music, and Video automatically harmonize with JWM's live accent, corner curvature, density, and motion settings.
  - Added `DynamicThemeCadence` in `src/jwm/features/wallpaper_colors.rs` (wired into `wallpaper_rotation.rs`) so 24-hour HEIC dynamic wallpapers smoothly re-extract solar-phase accents (96 buckets/day at local time, scaled with a 10 s floor for accelerated previews) without thrashing minute-by-minute crossfade frames.

### Pillar C — Symmetric Fluid Motion, Dock Magnification & Spatial Multitasking
- **Phase C1 (Symmetric Modal Retract & Dock Magnification — Landed in this cycle)**:
  - Add `IslandDismiss` retract ghost animation in `src/backend/compositor_common/dynamic_island.rs` and wire it into both X11 and Wayland compositors so closing any non-lock modal card smoothly contracts and fades back into its bar dock anchor (lock cards always dismiss instantly for security; `motion_enabled = false` snaps immediately).
  - Add pure `DockMagnification` proximity curve in `crates/xbar_core/src/components.rs` (cosine-bell falloff, stable click targets, zero-cost reduced-motion bypass) and integrate it into `crates/jwm_shell/src/edge_painter.rs` bottom Dock icons with refined active-indicator pills.
- **Phase C2 (Tiled reflow springs on X11 and Wayland)**:
  - Added critically damped 4-axis `RectSpring` and `WindowReflowTracker` in `src/backend/compositor_common/window_animation.rs` and wired both into X11 (`x11rb`/`xcb`) and Wayland (`wayland-udev`) `render_frame`, so tiled reflows, master resizes, snaps, and maximize transitions smoothly glide windows, shadows, glow, and borders in lockstep while interactive drags, fullscreen, wobbly, and reduced-motion snap cleanly.
  - Phase C7 covers the companion panels' motion.
- **Phase C3 (Spring-Morphing Snap Zones Landed)**:
  - Upgraded X11 and Wayland window snap previews (`expose.rs`, `config.rs`, `effects.rs`, `damage.rs`) with critically damped `RectSpring` zone morphing so dragging between half, quarter, and maximize snap zones glides smoothly while first appearance, capture veil selection, and reduced-motion stay instant and preserve existing pixel oracles.
  - Upgraded `jwm-shell` bottom Dock with accent-harmonized media artwork gradients, live playing equalizer cues, and right-sidebar Agent-waiting attention badges.

- **Phase C4 (Exposé workspace transfers)**:
  - [Exposé](expose.md) now supports dragging live windows to workspaces across unlocked displays. Press `M` for the keyboard equivalent. Both paths recheck the original client, tag membership, display identity and geometry before a move.
  - The strip shares workspace snapshots with Tags overview. The current workspace shows live thumbnails and other workspaces retain outlines. X11 and Wayland reuse cached title capsules and hints, preserve surviving positions during reflow and honor reduced motion.

- **Phase C5 (Dock pointer motion and window groups)**:
  - The [bottom Dock](shared-desktop-shell.md#dock-tasks-and-previews) follows pointer position continuously within fixed task targets. The shared motion state springs nearby icons up and settles them on leave, with an immediate reduced-motion bypass.
  - A 240 ms hover opens a read-only group of up to three windows sharing a nonempty application class on the same output's current workspace. The hovered task receives an accent outline. Focus and restore remain on the task buttons. Minimized tasks keep their existing single-window preview.
  - Running, focused and minimized tasks show a solid dot, short line and hollow dot respectively. Group previews retire on leave, panel hide and WM eligibility or output changes. Tests and runtime checks remain scoped to the exercised paths, with frontend-wide acceptance tracked separately.

- **Phase C6 (Layout movement and insertion feedback)**:
  - Layout motion uses a configurable spring curve and bypasses a second compositor interpolation when the WM already owns the trajectory. Existing configurations retain their chosen easing unless `animation.layout_easing` is set.
  - [Drag insertion](window-placement.md#layout-drag-previews-and-reserved-edges) shows the chosen tile position and affected neighbours from the drop planner. Scrolling keeps its existing primary cue. Keyboard exchanges and master promotion briefly outline the resulting slots.
  - [Monitor transfers](monitor-swap.md) give eligible visible tiles a bounded entry inside the destination. Actual input geometry and focus follow the existing transfer rules. Reduced motion is immediate. Runtime acceptance remains specific to the exercised backends and displays.

- **Phase C7 (Reversible edge panels)**:
  - The [sidebars and Dock](shared-desktop-shell.md#edge-panel-motion) share one motion clock per edge. They keep the configured delays, reverse on re-entry and follow the desktop motion preference. Manual dismissal and shell hiding are immediate.
  - Composited X11 reuses a server-side pixmap and suppresses a second window effect on the shell. Wayland moves a viewport over the painted controls. Pointer input follows the displayed position while Dock restore targets stay stable.
  - Nested screenshot readback respects each host's framebuffer orientation before clipping. Runtime validation on nested hosts covers the tested paths only. Physical multi-output and direct DRM/KMS acceptance remain separate.

- **Phase C8 (Workspace previews and transfers)**:
  - The [workspace overview](tags-overview.md) shares cell placement, window picking and drag feedback across X11, direct Wayland and nested Wayland. Each display's primary workspace can show live clients. Inactive workspaces keep their outlines.
  - A held window has a source outline and a destination preview. The first Escape cancels the drag and consumes its pending release. A completed move leaves the grid open with an explicit choice to follow or stay.
  - Nested hosts retain panel art and a separate foreground while sampling visible surface trees between them. The desktop still owns client callbacks and modal input remains with JWM.

- **Phase C9 (Live window switching)**
  - [Alt+Tab and App Windows](window-switcher.md) share a responsive page of up to five live previews. Titles, numbered shortcuts and per-application positions stay readable while the compositor updates window contents independently.
  - The switcher keeps its opening MRU order. A pointer press pins the visible page until release. Dragging off the original card cancels. A minimized entry stays minimized until confirmed.
  - Nested hosts now present the same panel as the other compositors. Touchpad gestures keep their own presentation. Window identity, tag visibility and lock state are checked before exposing client data or committing a choice.

- **Phase C10 (Searchable window overview)**
  - [Alt+E](expose.md) filters the opening set of visible windows by title and application. The search field shows the result count and stays available when the last match disappears.
  - Moving or closing a match removes it from the current search. Clearing the field restores the surviving windows in their original order and the previous selection when possible.
  - The nested Wayland hosts share the desktop grid, workspace targets and animation timing. They sample visible surface trees for the grid, workspace miniatures and drag preview using the desktop's existing frame callbacks.

- **Phase C11 (Window snapping in thirds)**
  - [Floating-window moves](window-placement.md#drag-and-snap) can preview and commit a third or two thirds of the usable work area. Changing Shift while holding the pointer still updates the target. Escape restores the initial placement.
  - The preview uses the actual drop rectangle. It shows the pixel dimensions and, where space permits, a diagram of the partition. Keyboard bindings, IPC and drag gestures use the same integer boundaries.
  - Nested Wayland hosts track the initiating window through release, keep ordinary application clicks available and share the compositor's preview controls. Reduced motion places the preview directly at its target.

- **Phase C12 (Snap Assist)**
  - [Snap Assist](window-placement.md#snap-assist) uses live switcher cards to choose a second floating window after a full-height edge drop. It offers three left-to-right ratios and keeps the first drop in place when the user skips the offer.
  - The picker rechecks candidate identities, active workspaces and both clients' size constraints before placement. It removes unavailable candidates and exits when none remain.
  - The last confirmed pair can respond to a same-side snap command as a unit. Independent moves and layout changes invalidate the stored geometry. Pointer and keyboard input share the same confirmation controls.

- **Phase C13 (Paired windows and movable desktop clocks)**
  - A [shared divider](window-placement.md#adjusting-a-window-pair) previews complementary frames before committing either window. Users can adjust the ratio, swap positions and minimize or restore the pair together.
  - The [desktop clock](../crates/jwm_desktop_clock/README.md#resident-desktop-widget) stores a separate position for each output. Dragging the face leaves its timer and alarm controls available. Bottom-layer widgets on Wayland receive pointer input only where higher surfaces leave them exposed.

- **Phase C14 (Split controls and ratio history)**
  - Right-clicking a [shared divider](window-placement.md#adjusting-a-window-pair) opens a panel with both window titles and a preview of the chosen split. Mouse and keyboard actions commit on matching release.
  - A pair remembers its previous confirmed boundary. Users can switch between the last two splits while both original windows are still eligible.
  - The window switcher offers `Shift+Enter` when it can restore both members of a minimized pair. Ordinary confirmation continues to restore the selected window independently.

- **Phase C15 (Saved split layout)**
  - The shared pair panel saves one explicit [split layout](window-placement.md#saving-a-split-layout), with app identities and the continuous divider proportion. A preview shows the saved apps and ratio. `K` saves and `R` restores.
  - Launcher searches `split` and `分屏` expose typed save and restore actions, including after restarting JWM or ending the live pair. Restore fits the saved proportion to the selected display's current work area.
  - Matching requires one visible floating window per identity on the selected workspace. Invalid, missing, ambiguous and incompatible candidates keep their placement. Saving replaces the previous layout. Forgetting removes only the saved memory.

### Pillar D — Desktop Dynamic Island Live Activities (AI & Cross-Device Unfair Advantage)
- **Phase D1 (Unified Live Activity Model — Landed in this cycle)**:
  - Introduce `crates/xbar_core/src/live_activity.rs`: a pure, priority-ordered `LiveActivityQueue` that synthesizes Recording, Agent Waiting/Running, Remote Sharing, Eva Voice, Active Media, and Focus Modes (DND / Caffeine) into bounded compact/expanded island capsules with accessible labels, semantic tones, and typed `UserAction` routes.
- **Phase D2 (CairoBar, Shared Scene & LiveActivityWatcher IPC Bridge Landed)**:
  - Added `NodeId::LiveActivity`, `Scene::add_live_activity`, `CairoBar::set_live_activity` / `set_semantic_tokens`, and non-blocking `LiveActivityWatcher` (`theme-ipc` feature) in `crates/xbar_core`, polling JWM's recording, DND, idle/caffeine, and Agent summary endpoints off the UI thread and projecting the top-priority live activity as a centered, WCAG-contrasting, non-overlapping Dynamic Island pill capsule.

- **Phase D3 (Live activity feed and actions)**:
  - The horizontal Relm and GTK headers now consume the shared read-only
    `get_live_activity` feed about every 700 ms. Recording time, connected
    sharing, agent attention, Eva, media and focus modes use one priority queue.
  - Left-click expands the activity list, right-click invokes the primary
    action, and keyboard navigation supports media transport. Recording stop
    requires a second confirmation that expires after five seconds.
  - Lock states hide metadata. Remote counts use short-lived local reports
    from actual streams in newly started sharing hosts. Integration and runtime
    acceptance remain limited to the documented headers and tested backends.

---

## 3. Validation & Non-Regression Standards

Every phase must preserve:
1. **Dual-backend parity**: `x11rb`, `xcb`, `wayland-udev`, and nested Wayland share all pure geometry/motion/palette math in `compositor_common` and `xbar_core`.
2. **Accessibility & Contrast**: Automated WCAG 4.5:1 normal-text checks in `ui_theme.rs` and `GTK_A11Y=test` checks in `jwm_content_ui` remain green.
3. **Reduced Motion**: `[animation] enabled = false` or `speed = "instant"` snaps all new springs/magnification curves with zero lingering frame requests.
4. **Security & Lock Boundaries**: Session lock and monitor lock surfaces never retain dismiss ghosts and never expose backdrop content.
5. **Required Checks**:
   - `scripts/test.sh -p xbar_core --all-features --all-targets`
   - `scripts/test.sh --lib -- ui_theme:: dynamic_island:: system_ui_panel::`
   - `cargo clippy --locked --lib --bins --tests --no-deps -- -D warnings`
   - `cargo check --locked --all-targets`
