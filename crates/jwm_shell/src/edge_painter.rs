use super::{Action, Hit, Panel};
use anyhow::Result;
use cairo::{Context, LinearGradient};
use xbar_core::components::{DockIndicator, DockTaskLayout, Interaction};
use xbar_core::model::{BarSnapshot, ShellRoute, UserAction};
use xbar_core::shell_palette::{Color, ShellPalette};
// The full level card scrolls. Only the track accepts absolute clicks.
pub(super) const LEVEL_TOP: f64 = 30.0;
pub(super) const LEVEL_FOOT: f64 = 18.0;

thread_local! {
    static DRAW_DENSITY: std::cell::Cell<f64> = const { std::cell::Cell::new(1.0) };
    static INHERITED_FONT: std::cell::RefCell<(String,f64,String)> = std::cell::RefCell::new(("Sans".into(),1.0,"Sans 11".into()));
}
pub(crate) fn set_font(description: Option<&str>) {
    let description = description.unwrap_or("Sans 11");
    INHERITED_FONT.with(|font| {
        let mut font = font.borrow_mut();
        if font.2 != description {
            let (family, size) = xbar_core::theme_inheritance::font_spec(description);
            *font = (family, f64::from(size) / 11.0, description.to_owned());
        }
    });
}

pub(crate) struct Painter<'a> {
    pub(crate) ctx: &'a Context,
    pub(crate) panel: &'a mut Panel,
    pub(crate) snapshot: &'a BarSnapshot,
    pub(crate) tasks: &'a [crate::ipc::Task],
    pub(crate) dark: bool,
    pub(crate) tokens: Option<xbar_core::shell_palette::SemanticTokens>,
    pub(crate) agents: Option<xbar_core::agent_summary::AgentSummary>,
}

impl Painter<'_> {
    fn palette(&self) -> ShellPalette {
        let base = ShellPalette::for_dark(self.dark);
        self.tokens.map_or(base, |tokens| base.with_tokens(tokens))
    }

    /// Reserve a separate end cap for dismissal instead of overlaying an
    /// existing task, slider, or launcher hit target.
    pub(crate) fn draw(&mut self, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
        self.draw_scaled(x, y, w, h, None)
    }

    fn draw_scaled(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        keyboard: Option<bool>,
    ) -> Result<()> {
        let density = self
            .tokens
            .map_or(1.0, |tokens| f64::from(tokens.density))
            .clamp(0.8, 1.25);
        if w < 1.0 || h < 1.0 {
            return Ok(());
        }
        let start = self.panel.hits.len();
        self.ctx.save()?;
        let previous_density = DRAW_DENSITY.with(|current| current.replace(density));
        self.ctx.scale(density, density);
        let result = match keyboard {
            Some(active) => self.draw_keyboard_unscaled(
                x / density,
                y / density,
                w / density,
                h / density,
                active,
            ),
            None => self.draw_unscaled(x / density, y / density, w / density, h / density),
        };
        let restored = self.ctx.restore();
        DRAW_DENSITY.with(|current| current.set(previous_density));
        result?;
        restored?;
        for hit in &mut self.panel.hits[start..] {
            for coordinate in &mut hit.rect {
                *coordinate *= density;
            }
            if let Some((_, top, height)) = &mut hit.slider {
                *top *= density;
                *height *= density;
            }
        }
        Ok(())
    }

    fn draw_unscaled(&mut self, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
        let size = (w.min(h) - 12.0).clamp(1.0, 28.0);
        let reserve = size + 12.0;
        let (rect, arrow) = if self.panel.edge.is_vertical() {
            if w >= 32.0 && h > reserve + 60.0 {
                match self.panel.edge {
                    xbar_core::BarEdge::Left => self.left(x, y, w, h - reserve)?,
                    _ => self.right(x, y, w, h - reserve)?,
                }
            }
            (
                [
                    x + (w - size) / 2.0,
                    y + h - size - ((h - size) / 2.0).min(6.0),
                    size,
                    size,
                ],
                if self.panel.edge == xbar_core::BarEdge::Left {
                    "←"
                } else {
                    "→"
                },
            )
        } else {
            if h >= 32.0 && w > reserve + 60.0 {
                self.bottom(x, y, w - reserve, h)?;
            }
            (
                [
                    x + w - size - ((w - size) / 2.0).min(6.0),
                    y + (h - size) / 2.0,
                    size,
                    size,
                ],
                "↓",
            )
        };
        self.button(rect, arrow, Action::HidePanel, false)
    }

    /// Native keyboard support is advertised only by adapters that implement it.
    /// Reserve a second end cap so it cannot overlap dismissal or content.
    pub(crate) fn draw_with_keyboard(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        active: bool,
    ) -> Result<()> {
        self.draw_scaled(x, y, w, h, Some(active))
    }

    fn draw_keyboard_unscaled(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        active: bool,
    ) -> Result<()> {
        let size = (w.min(h) - 12.0).clamp(1.0, 28.0);
        let reserve = size + 12.0;
        if self.panel.edge.is_vertical() && h > reserve + 100.0 {
            self.draw_unscaled(x, y, w, h - reserve)?;
            self.button(
                [x + (w - size) / 2.0, y + h - reserve + 6.0, size, size],
                "⌨",
                Action::KeyboardMode,
                active,
            )
        } else if !self.panel.edge.is_vertical() && w > reserve + 100.0 {
            self.draw_unscaled(x, y, w - reserve, h)?;
            self.button(
                [x + w - reserve + 6.0, y + (h - size) / 2.0, size, size],
                "⌨",
                Action::KeyboardMode,
                active,
            )
        } else {
            self.draw_unscaled(x, y, w, h)
        }
    }

    fn ink(&self) {
        color(self.ctx, self.palette().ink);
    }

    fn button_radius(&self) -> f64 {
        f64::from(
            self.tokens
                .unwrap_or_else(|| self.palette().tokens())
                .button_radius(),
        )
    }

    fn control_surface(
        &self,
        rect: [f64; 4],
        selected: bool,
        hovered: bool,
        pressed: bool,
    ) -> Result<Color> {
        let [x, y, w, h] = rect;
        let style = self
            .palette()
            .button(selected, Interaction::resolve(true, hovered, pressed));
        rounded(self.ctx, x, y, w, h, self.button_radius());
        let gradient = LinearGradient::new(x, y, x, y + h);
        gradient_stop(&gradient, 0.0, style.top);
        gradient_stop(&gradient, 1.0, style.bottom);
        self.ctx.set_source(&gradient)?;
        self.ctx.fill_preserve()?;
        if let Some(wash) = style.wash {
            color(self.ctx, wash);
            self.ctx.fill_preserve()?;
        }
        color(self.ctx, style.rim);
        self.ctx.set_line_width(0.8);
        self.ctx.stroke()?;
        Ok(style.ink)
    }

    fn physical_rect(&self, rect: [f64; 4]) -> [f64; 4] {
        let density = DRAW_DENSITY.with(std::cell::Cell::get);
        rect.map(|coordinate| coordinate * density)
    }

    fn pressed(&self, rect: [f64; 4], action: &Action) -> bool {
        self.panel.pressed.as_ref().is_some_and(|hit| {
            hit.slider.is_none() && &hit.action == action && hit.rect == self.physical_rect(rect)
        })
    }

    fn button(
        &mut self,
        rect: [f64; 4],
        label: &str,
        action: Action,
        selected: bool,
    ) -> Result<()> {
        let [x, y, w, h] = rect;
        let hovered = self.panel.hovered == Some(self.panel.hits.len());
        let pressed = self.pressed(rect, &action);
        // Elevation marks the selected control. Resting controls stay on
        // the shared sheet, with stable bounds throughout pointer interaction.
        if selected {
            for (spread, alpha) in [(2.0, 0.035), (1.0, 0.06)] {
                rounded(
                    self.ctx,
                    x - spread / 2.0,
                    y + 1.5,
                    w + spread,
                    h + spread,
                    self.button_radius(),
                );
                let [r, g, b, _] = self.palette().accent;
                self.ctx
                    .set_source_rgba(r.into(), g.into(), b.into(), alpha);
                self.ctx.fill()?;
            }
        }
        let ink = self.control_surface(rect, selected, hovered, pressed)?;
        color(self.ctx, ink);
        if !label.is_empty() && !symbol(self.ctx, label, rect)? {
            text(
                self.ctx,
                label,
                [x + 2.0, y + 2.0, w - 4.0, h - 4.0],
                13.0,
                true,
            )?;
        }
        self.panel.hits.push(Hit {
            rect,
            action,
            slider: None,
            enabled: true,
            slider_value: None,
        });
        Ok(())
    }

    fn flat_button(&mut self, rect: [f64; 4], label: &str, action: Action) -> Result<()> {
        self.flat_button_enabled(rect, label, action, true)
    }

    fn flat_button_enabled(
        &mut self,
        rect: [f64; 4],
        label: &str,
        action: Action,
        enabled: bool,
    ) -> Result<()> {
        let [x, y, w, h] = rect;
        let pressed = self.pressed(rect, &action);
        let style = self.palette().button(
            false,
            Interaction::resolve(
                enabled,
                self.panel.hovered == Some(self.panel.hits.len()),
                pressed,
            ),
        );
        if let Some(wash) = style.wash {
            rounded(self.ctx, x, y, w, h, self.button_radius());
            color(self.ctx, wash);
            self.ctx.fill()?;
        }
        color(self.ctx, style.ink);
        if !label.is_empty() && !symbol(self.ctx, label, rect)? {
            text(self.ctx, label, rect, 14.0, true)?;
        }
        self.panel.hits.push(Hit {
            rect,
            action,
            slider: None,
            enabled,
            slider_value: None,
        });
        Ok(())
    }

    fn rule(&self, x: f64, y: f64, w: f64) -> Result<()> {
        color(self.ctx, self.palette().divider);
        self.ctx.move_to(x, y);
        self.ctx.line_to(x + w, y);
        self.ctx.set_line_width(1.0);
        self.ctx.stroke()?;
        Ok(())
    }

    pub(crate) fn left(&mut self, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
        use xbar_core::controls::WorkspaceNavigation;
        use xbar_core::edge_shell::LauncherLayout as Layout;

        let shortcuts = [
            (
                "▦",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Applications)),
            ),
            ("▱", Action::Files),
            (">_", Action::Terminal),
            ("◎", Action::Browser),
            (
                "clipboard",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Clipboard)),
            ),
            ("♫", Action::MediaOpen),
        ];
        let tags = self.snapshot.view().header_tags();
        let Some(nav) = WorkspaceNavigation::new(&tags, self.snapshot.active_tag) else {
            return Ok(());
        };
        let layout = Layout::fit(
            w,
            h,
            shortcuts.len(),
            self.agents.map(|_| self.panel.agents_expanded),
            tags.len(),
            nav.index,
        );
        let size = layout.size;
        let row = layout.row_height;
        let gap = layout.gap;
        let mut cy = y + Layout::INSET;
        for (label, action) in shortcuts.into_iter().take(layout.shortcuts) {
            self.button([x + (w - size) / 2.0, cy, size, size], label, action, false)?;
            cy += size + gap;
        }

        // Wider pills distinguish the session and workspace groups from
        // application icons and leave room for counts and two-digit labels.
        let width = (w - 8.0).min(50.0);
        let bx = x + (w - width) / 2.0;
        let center = x + w / 2.0;
        let palette = self.palette();
        let warning = self.tokens.unwrap_or_else(|| palette.tokens()).warning;
        let ctx = self.ctx;
        let diamond = |cx: f64, cy: f64, ink| -> Result<()> {
            ctx.new_path();
            ctx.move_to(cx, cy - 3.0);
            ctx.line_to(cx + 3.0, cy);
            ctx.line_to(cx, cy + 3.0);
            ctx.line_to(cx - 3.0, cy);
            ctx.close_path();
            color(ctx, warning);
            ctx.fill_preserve()?;
            color(ctx, ink);
            ctx.set_line_width(1.0);
            ctx.stroke()?;
            Ok(())
        };
        if layout.agents
            && let Some(summary) = self.agents
        {
            let expanded = self.panel.agents_expanded;
            self.button([bx, cy, width, size], "", Action::ToggleAgents, expanded)?;
            let ink = palette.button(expanded, Interaction::Rest).ink;
            color(ctx, ink);
            symbol(ctx, "agents", [bx, cy - 2.0, width, size])?;
            // Keep disclosure, provider status and counts in separate slots.
            // The button stays put as sessions update or the picker opens.
            if width >= 40.0 {
                let tip = if expanded { -1.5 } else { 1.5 };
                let ax = bx + width - 8.0;
                let ay = cy + size * 0.36;
                ctx.move_to(ax - 2.5, ay - tip);
                ctx.line_to(ax, ay + tip);
                ctx.line_to(ax + 2.5, ay - tip);
                ctx.set_line_width(1.4);
                ctx.stroke()?;
                if summary.available && summary.unknown > 0 {
                    text(ctx, "?", [bx + 2.0, ay - 6.0, 12.0, 12.0], 10.0, true)?;
                } else if summary.available && summary.waiting > 0 {
                    diamond(bx + 8.0, ay, ink)?;
                }
            }
            let bottom = cy + size - 14.0;
            color(ctx, ink);
            if summary.available {
                // Fit each count independently, including 3-4 digit values.
                let half = (width - 6.0) / 2.0;
                for (left, count) in [(bx, summary.running), (center + 3.0, summary.waiting)] {
                    text(
                        ctx,
                        &count.to_string(),
                        [left, bottom, half, 13.0],
                        10.0,
                        true,
                    )?;
                }
                text(ctx, "/", [center - 3.0, bottom, 6.0, 13.0], 9.0, true)?;
            } else {
                text(ctx, "?", [bx, bottom, width, 13.0], 10.0, true)?;
            }
            cy += size + gap;
            if expanded {
                let action = Action::Model(UserAction::OpenShellHub(ShellRoute::AgentSessions));
                if summary.picker_available {
                    self.button([bx, cy, width, row], "↗", action, false)?;
                } else {
                    self.flat_button_enabled([bx, cy, width, row], "", action, false)?;
                    color(ctx, palette.muted_ink);
                    let top = cy + (row - 26.0) / 2.0;
                    text(ctx, "Picker", [x, top, w, 13.0], 9.0, true)?;
                    text(ctx, "unavailable", [x, top + 13.0, w, 13.0], 8.0, true)?;
                }
                cy += row + gap;
            }
        }
        let view = |tag| {
            Action::Model(UserAction::ViewTagOn {
                tag,
                monitor: self.snapshot.monitor,
            })
        };
        if !layout.workspaces.is_empty() {
            self.rule(
                bx + width * 0.15,
                cy + (layout.section - gap) / 2.0,
                width * 0.7,
            )?;
            cy += layout.section;
        }
        let columns = if layout.paired_width.is_some() { 2 } else { 1 };
        for group in tags[layout.workspaces.clone()].chunks(columns) {
            for (column, tag) in group.iter().enumerate() {
                // A lone final workspace spans the row. The hit map and
                // keyboard order follow the same row-major paint traversal.
                let (left, cell) = match layout.paired_width {
                    Some(cell) if group.len() == 2 => {
                        let dx = Layout::COLUMN_GAP / 2.;
                        (
                            if column == 0 {
                                center - dx - cell
                            } else {
                                center + dx
                            },
                            cell,
                        )
                    }
                    _ => (bx, width),
                };
                let state = tag.state;
                self.button([left, cy, cell, row], "", view(tag.id), state.selected)?;
                let ink = palette.button(state.selected, Interaction::Rest).ink;
                color(ctx, ink);
                text(
                    ctx,
                    &tag.number.to_string(),
                    [left, cy, cell, row - 5.0],
                    14.0,
                    true,
                )?;
                let mark_x = left + cell / 2.0;
                let mark_y = cy + row - 5.5;
                if state.urgent {
                    diamond(mark_x, mark_y, ink)?;
                } else if state.occupied || state.filled {
                    ctx.new_path();
                    ctx.arc(mark_x, mark_y, 1.8, 0.0, std::f64::consts::TAU);
                    ctx.fill()?;
                }
            }
            cy += row + gap;
        }
        let Some(next) = layout.next else {
            return Ok(());
        };

        let fy = y + h - row - Layout::INSET;
        let page = nav.index / layout.page_size;
        let pages = tags.len().div_ceil(layout.page_size);
        let pager_top = if layout.previous.is_some() {
            fy - row - gap
        } else {
            fy
        };
        let indicator_y = pager_top - (layout.section + gap) / 2.0;
        if pages > 1 && !layout.workspaces.is_empty() {
            // Keep the pager directly above the destination button. A
            // diamond on a different page locates an urgent hidden window.
            let spacing = (width / pages as f64).min(9.0);
            if spacing >= 8.0 {
                for (i, group) in tags.chunks(layout.page_size).enumerate() {
                    let cx = center + (i as f64 - (pages - 1) as f64 / 2.0) * spacing;
                    if i != page && group.iter().any(|tag| tag.state.urgent) {
                        diamond(cx, indicator_y, palette.ink)?;
                        continue;
                    }
                    let (extent, ink) = if i == page {
                        (7.0, palette.accent)
                    } else {
                        (3.0, palette.muted_ink)
                    };
                    rounded(ctx, cx - extent / 2.0, indicator_y - 1.5, extent, 3.0, 1.5);
                    color(ctx, ink);
                    ctx.fill()?;
                }
            } else {
                let inset = if width >= 40.0 { 8.0 } else { 0.0 };
                if inset > 0.0
                    && tags
                        .iter()
                        .enumerate()
                        .any(|(i, tag)| !layout.workspaces.contains(&i) && tag.state.urgent)
                {
                    diamond(bx + 4.0, indicator_y, palette.ink)?;
                }
                color(ctx, palette.muted_ink);
                text(
                    ctx,
                    &format!("{}/{}", page + 1, pages),
                    [bx + inset, indicator_y - 6.0, width - 2.0 * inset, 12.0],
                    10.0,
                    true,
                )?;
            }
        } else if layout.shortcuts > 0 {
            self.rule(bx + width * 0.15, indicator_y, width * 0.7)?;
        }
        if let Some(previous) = layout.previous {
            let tag = tags[previous];
            self.button(
                [bx, pager_top, width, row],
                &format!("←{}", tag.number),
                view(tag.id),
                false,
            )?;
        }
        let tag = tags[next];
        self.button(
            [bx, fy, width, row],
            &format!("→{}", tag.number),
            view(tag.id),
            false,
        )
    }

    pub(crate) fn right(&mut self, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
        let layout = xbar_core::level_rail::LevelRailLayout::fit(x, y, w, h);
        let palette = self.palette();
        if let Some(rect) = layout.notice {
            self.flat_button(
                rect,
                "♧",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Notifications)),
            )?;
            if self.agents.is_some_and(|agents| agents.waiting > 0) {
                let [bx, cy, size, _] = rect;
                color(self.ctx, palette.accent);
                self.ctx
                    .arc(bx + size - 7.0, cy + 7.0, 3.5, 0.0, std::f64::consts::TAU);
                self.ctx.fill()?;
            }
        }
        let mut controls = [
            (
                true,
                if self.snapshot.audio.muted {
                    "mute"
                } else {
                    "speaker"
                },
                self.snapshot.audio.volume_percent,
            ),
            (false, "☼", self.snapshot.brightness.percent),
        ];
        // A single slot should still be useful on a machine without audio.
        if layout.levels[1].is_none() && controls[0].2.is_none() && controls[1].2.is_some() {
            controls.swap(0, 1);
        }
        for ((audio, label, value), rect) in controls
            .into_iter()
            .zip(layout.levels.into_iter().flatten())
        {
            let [bx, cy, size, sh] = rect;
            let hovered = self.panel.hovered.is_some_and(|index| {
                index == self.panel.hits.len() || index == self.panel.hits.len() + 1
            });
            let icon = [bx, cy, size, LEVEL_TOP - 1.0];
            let action = Action::Model(if audio && value.is_some() {
                UserAction::ToggleMute
            } else {
                UserAction::OpenShellHub(ShellRoute::Hub)
            });
            let dragging = self
                .panel
                .pressed
                .as_ref()
                .filter(|hit| hit.slider.is_some_and(|(is_audio, ..)| is_audio == audio));
            let pressed = self.pressed(icon, &action) || dragging.is_some();
            let reading = value.map(|n| dragging.and_then(|hit| hit.slider_value).unwrap_or(n));
            self.control_surface(rect, false, hovered, pressed)?;
            let muted = audio && self.snapshot.audio.muted;
            color(
                self.ctx,
                if muted || value.is_none() {
                    palette.muted_ink
                } else {
                    palette.ink
                },
            );
            symbol(self.ctx, label, icon)?;
            self.panel.hits.push(Hit {
                rect: icon,
                action,
                slider: None,
                enabled: true,
                slider_value: None,
            });

            // The grip extends past both endpoints. Include the whole grip
            // in the target and clamp the extra area to 0 or 100 during input.
            // Pressing the top of a full-volume grip must never toggle mute.
            const GRIP_MARGIN: f64 = 5.0;
            let hit_height = sh - LEVEL_TOP - LEVEL_FOOT;
            let top = cy + LEVEL_TOP + GRIP_MARGIN;
            let length = hit_height - 2.0 * GRIP_MARGIN;
            let center = bx + size / 2.0;
            if let Some(value) = reading {
                rounded(self.ctx, center - 6.0, top, 12.0, length, 6.0);
                color(self.ctx, palette.track);
                self.ctx.fill()?;
                if length >= 48.0 && size >= 32.0 {
                    for mark in 1..=3 {
                        let y = top + length * (mark as f64 / 4.0);
                        let tick = if mark == 2 { 5.0 } else { 3.0 };
                        self.rule(center - 9.0 - tick, y, tick)?;
                        self.rule(center + 9.0, y, tick)?;
                    }
                }
                let fill = length * value.as_f64() / 100.0;
                let accent = if muted {
                    palette.muted_ink
                } else {
                    palette.accent
                };
                if fill > 0.0 {
                    rounded(self.ctx, center - 6.0, top + length - fill, 12.0, fill, 6.0);
                    color(self.ctx, accent);
                    self.ctx.fill()?;
                }
                let grip = size.min(if hovered || pressed { 22.0 } else { 18.0 });
                rounded(
                    self.ctx,
                    center - grip / 2.0,
                    top + length - fill - 4.0,
                    grip,
                    8.0,
                    4.0,
                );
                // Contrast the thumb with the actual fill, including the
                // neutral muted level in a dark theme with a bright accent.
                let thumb = ShellPalette { accent, ..palette }.button(true, Interaction::Rest);
                color(self.ctx, thumb.ink);
                self.ctx.fill_preserve()?;
                color(self.ctx, accent);
                self.ctx.set_line_width(1.4);
                self.ctx.stroke()?;
            } else {
                // A broken rail and no grip distinguish unavailable hardware
                // from an enabled control set to zero.
                self.ctx.save()?;
                color(self.ctx, palette.divider);
                self.ctx.set_line_width(3.0);
                self.ctx.set_line_cap(cairo::LineCap::Round);
                self.ctx.set_dash(&[4.0, 6.0], 0.0);
                self.ctx.move_to(center, top);
                self.ctx.line_to(center, top + length);
                self.ctx.stroke()?;
                self.ctx.restore()?;
            }
            let reading = reading.map_or_else(|| "—".to_owned(), |n| format!("{}%", n.rounded()));
            color(
                self.ctx,
                if muted || value.is_none() {
                    palette.muted_ink
                } else {
                    palette.ink
                },
            );
            text(
                self.ctx,
                &reading,
                [bx, cy + sh - LEVEL_FOOT, size, LEVEL_FOOT - 1.0],
                10.5,
                true,
            )?;
            self.panel.hits.push(Hit {
                rect: [bx, cy + LEVEL_TOP, size, hit_height],
                action: Action::Model(if audio {
                    UserAction::ToggleMute
                } else {
                    UserAction::OpenShellHub(ShellRoute::Hub)
                }),
                slider: Some((audio, top, length)),
                enabled: value.is_some(),
                slider_value: value,
            });
        }
        if let Some([_, by, ..]) = layout.shortcuts[0] {
            self.rule(x + w * 0.25, by - 6.0, w * 0.5)?;
        }
        let shortcuts = [
            ("activity", ShellRoute::LiveActivities),
            ("◐", ShellRoute::Theme),
            ("▤", ShellRoute::Calendar),
            ("▣", ShellRoute::Wallpaper),
        ];
        for ((label, route), rect) in shortcuts
            .into_iter()
            .zip(layout.shortcuts.into_iter().flatten())
        {
            self.button(
                rect,
                label,
                Action::Model(UserAction::OpenShellHub(route)),
                false,
            )?;
        }
        self.flat_button(
            layout.footer,
            "⚙",
            Action::Model(UserAction::OpenShellHub(ShellRoute::Hub)),
        )
    }

    pub(crate) fn bottom(&mut self, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
        let size = (h - 20.0).clamp(1.0, 42.0);
        let cy = y + (h - size) / 2.0;
        // Keep play/pause longest. Restore the artwork shortcut, then both
        // skip buttons, then the metadata as space becomes available.
        let media_width = if size < 16.0 || w < 224.0 {
            0.0
        } else if w >= 1000.0 {
            306.0
        } else if w >= 800.0 {
            268.0
        } else if w >= 640.0 {
            218.0
        } else if w >= 416.0 {
            164.0
        } else if w >= 288.0 {
            96.0
        } else {
            50.0
        };
        let skips = media_width >= 164.0;
        let controls_x = x + media_width - if skips { 104.0 } else { 36.0 };
        let media = &self.snapshot.media;
        let player = media
            .player
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let playing = media.playback == xbar_core::MediaPlayback::Playing && player.is_some();
        let palette = self.palette();
        if media_width >= 96.0 {
            // On laptop widths give the track a few more characters without
            // moving the transport or changing the task budget.
            let narrow = media_width == 218.0;
            let art = size.min(if narrow { 28.0 } else { 36.0 });
            let ax = x + if narrow { 16.0 } else { 20.0 };
            let ay = y + (h - art) / 2.0;
            self.flat_button(
                [x + 14.0, cy, controls_x - x - 18.0, size],
                "",
                Action::MediaOpen,
            )?;
            // Shade away from the shared foreground to retain contrast with
            // light wallpaper accents as well as the default blue.
            let style = palette.button(true, Interaction::Rest);
            let mut shade = style.top;
            for channel in &mut shade[..3] {
                *channel = if style.ink[0] > 0.5 {
                    *channel * 0.35
                } else {
                    *channel * 0.7 + 0.3
                };
            }
            rounded(self.ctx, ax, ay, art, art, self.button_radius().min(9.0));
            let gradient = LinearGradient::new(ax, ay, ax + art, ay + art);
            gradient_stop(&gradient, 0.0, style.top);
            gradient_stop(&gradient, 1.0, shade);
            self.ctx.set_source(&gradient)?;
            self.ctx.fill()?;
            color(self.ctx, style.ink);
            if playing {
                // A static waveform also conveys playback under reduced motion.
                let unit = art / 16.0;
                for (i, height) in [4., 7., 10., 6., 3.].into_iter().enumerate() {
                    let left = ax + (3.5 + 2.0 * i as f64) * unit;
                    let top = ay + (art - height * unit) / 2.0;
                    rounded(self.ctx, left, top, unit, height * unit, 0.5 * unit);
                    self.ctx.fill()?;
                }
            } else {
                symbol(self.ctx, "♫", [ax, ay, art, art])?;
            }
            if media_width >= 218.0 {
                let tx = ax + art + if narrow { 6.0 } else { 10.0 };
                let tw = controls_x - tx - 4.0;
                let title = media
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let artist = media
                    .artist
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let headline = title.or(player).unwrap_or("JWM Player");
                let subtitle =
                    artist
                        .or(player)
                        .filter(|s| *s != headline)
                        .unwrap_or(match player {
                            None => "Open player",
                            Some(_) if playing => "Playing",
                            Some(_) if media.playback == xbar_core::MediaPlayback::Paused => {
                                "Paused"
                            }
                            Some(_) => "Stopped",
                        });
                let font_scale = INHERITED_FONT.with(|font| font.borrow().1)
                    / DRAW_DENSITY.with(std::cell::Cell::get);
                let two_lines = size >= 36.0 && 16.0 * font_scale <= size * 0.5;
                self.ink();
                text(
                    self.ctx,
                    headline,
                    [tx, cy, tw, if two_lines { size * 0.5 } else { size }],
                    if narrow { 11.0 } else { 12.5 },
                    false,
                )?;
                if two_lines {
                    color(self.ctx, palette.muted_ink);
                    text(
                        self.ctx,
                        subtitle,
                        [tx, cy + size * 0.5, tw, size * 0.5],
                        10.0,
                        false,
                    )?;
                }
            }
        }
        if media_width > 0.0 {
            let has_player = player.is_some();
            let transport = |index: f64| [controls_x + index * 34.0, cy, 30.0, size];
            if skips {
                self.flat_button_enabled(
                    transport(0.0),
                    "previous",
                    Action::MediaPrevious,
                    has_player,
                )?;
            }
            // Keep a full-height target while centering the primary action
            // on a square surface between the quieter skip controls.
            let play = transport(if skips { 1.0 } else { 0.0 });
            let action = Action::Model(UserAction::MediaPlayPause);
            let hovered = self.panel.hovered == Some(self.panel.hits.len());
            let pressed = self.pressed(play, &action);
            self.flat_button(play, "", action)?;
            let edge = size.min(play[2]);
            let key = [
                play[0] + (play[2] - edge) / 2.0,
                y + (h - edge) / 2.0,
                edge,
                edge,
            ];
            let ink = self.control_surface(key, has_player, hovered, pressed)?;
            color(self.ctx, ink);
            symbol(self.ctx, if playing { "Ⅱ" } else { "▶" }, key)?;
            if skips {
                self.flat_button_enabled(transport(2.0), "next", Action::MediaNext, has_player)?;
            }
            color(self.ctx, palette.divider);
            self.ctx.set_line_width(1.0);
            self.ctx.move_to(x + media_width + 8.0, cy + 7.0);
            self.ctx.line_to(x + media_width + 8.0, cy + size - 7.0);
            self.ctx.stroke()?;
        }
        let trailing = if w > 480.0 {
            142.0
        } else if w > 320.0 {
            100.0
        } else if w > 130.0 {
            50.0
        } else {
            0.0
        };
        let start = x + if media_width > 0.0 {
            media_width + 24.0
        } else if w < 96.0 {
            4.0
        } else {
            14.0
        };
        let end = x + w - trailing - if w < 96.0 { 4.0 } else { 10.0 };
        let available = (end - start).max(0.0);
        let fallback = self.tasks.is_empty() && available >= 210.0;
        let layout = DockTaskLayout::fit(available, self.tasks.len().max(usize::from(fallback)));
        let mut cx = start + (available - layout.span()) / 2.0;
        if fallback {
            self.button(
                [cx, cy, layout.task_width, size],
                if self.snapshot.client_name.is_empty() {
                    "Desktop"
                } else {
                    &self.snapshot.client_name
                },
                Action::Model(UserAction::OpenShellHub(ShellRoute::Applications)),
                false,
            )?;
            cx += layout.task_width + layout.gap;
        }
        let focused = self
            .tasks
            .iter()
            .position(|task| task.is_focused && !task.is_minimized);
        let (offset, off_page) = self.panel.dock.page.reconcile(
            self.panel.task_offset,
            layout.visible,
            self.tasks,
            focused,
            |task| (self.snapshot.wm_session_id, task.id, task.incarnation),
        );
        self.panel.task_offset = offset;
        for task in self.tasks.iter().cycle().skip(offset).take(layout.visible) {
            let item_axis = (cx + layout.task_width * 0.5) as f32;
            let scale = self.panel.dock.motion.scale_for_item(item_axis);
            self.task_button([cx, cy, layout.task_width, size], task, scale)?;
            cx += layout.task_width + layout.gap;
        }
        if layout.more_width > 0.0 {
            let hidden = self.tasks.len().saturating_sub(layout.visible);
            self.button(
                [cx, cy, layout.more_width, size],
                &if hidden == 0 {
                    "+".into()
                } else if layout.more_width < DockTaskLayout::MORE_WIDTH {
                    "›".into()
                } else {
                    format!("+{hidden}")
                },
                if hidden > 0 {
                    Action::CycleTasks
                } else {
                    Action::Model(UserAction::OpenShellHub(ShellRoute::Applications))
                },
                false,
            )?;
            if hidden > 0 {
                // The strip marks the visible part of the circular inventory.
                // A range which crosses the last item continues on the left.
                let left = cx + 5.0;
                let width = layout.more_width - 10.0;
                let top = cy + size + 4.0;
                let unit = width / self.tasks.len() as f64;
                let from = offset as f64 * unit;
                let span = (layout.visible as f64 * unit).clamp(3.0, width - 3.0);
                rounded(self.ctx, left, top, width, 2.5, 1.25);
                color(self.ctx, palette.track);
                self.ctx.fill()?;
                color(self.ctx, palette.accent);
                rounded(
                    self.ctx,
                    left + from,
                    top,
                    span.min(width - from),
                    2.5,
                    1.25,
                );
                if from + span > width {
                    rounded(self.ctx, left, top, from + span - width, 2.5, 1.25);
                }
                self.ctx.fill()?;
                if let Some(index) = off_page {
                    // A separate dot locates the active window while browsing.
                    color(self.ctx, palette.ink);
                    let at = left + (index as f64 + 0.5) * unit;
                    self.ctx
                        .arc(at, top + 1.25, 2.0, 0.0, std::f64::consts::TAU);
                    self.ctx.fill()?;
                }
            }
        }
        if w > 480.0 {
            self.flat_button(
                [x + w - 132.0, cy, 34.0, size],
                "⌕",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Applications)),
            )?;
            color(self.ctx, self.palette().divider);
            self.ctx.move_to(x + w - 88.0, cy + 7.0);
            self.ctx.line_to(x + w - 88.0, cy + size - 7.0);
            self.ctx.stroke()?;
            self.flat_button(
                [x + w - 78.0, cy, 34.0, size],
                "clipboard",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Clipboard)),
            )?;
            self.flat_button(
                [x + w - 38.0, cy, 30.0, size],
                "▦",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Hub)),
            )?;
        } else if w > 320.0 {
            self.flat_button(
                [x + w - 88.0, cy, 34.0, size],
                "⌕",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Applications)),
            )?;
            self.flat_button(
                [x + w - 42.0, cy, 34.0, size],
                "▦",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Hub)),
            )?;
        } else if w > 130.0 {
            self.flat_button(
                [x + w - 42.0, cy, 34.0, size],
                "▦",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Hub)),
            )?;
        }
        Ok(())
    }

    fn task_button(
        &mut self,
        rect: [f64; 4],
        task: &crate::ipc::Task,
        icon_scale: f32,
    ) -> Result<()> {
        let [x, y, w, h] = rect;
        let action = self
            .snapshot
            .minimized_windows
            .iter()
            .find(|window| window.token.get() == task.id && task.is_minimized)
            .map(|window| {
                let [x, y, w, h] = self.physical_rect(rect);
                Action::Model(UserAction::RestoreWindow {
                    window: window.token,
                    wm_session_id: self.snapshot.wm_session_id,
                    minimized_generation: self.snapshot.wm_sequence.unwrap_or_default(),
                    geometry: xbar_core::DockItemGeometry::new(
                        self.panel.placement.x.saturating_add(x.round() as i32),
                        self.panel.placement.y.saturating_add(y.round() as i32),
                        w.round().max(1.0) as u32,
                        h.round().max(1.0) as u32,
                    ),
                })
            })
            .unwrap_or(Action::FocusWindow {
                id: task.id,
                incarnation: task.incarnation,
            });
        let palette = self.palette();
        let mark = DockIndicator::for_task(task.is_focused, task.is_minimized);
        let selected = mark == DockIndicator::Focused;
        if mark == DockIndicator::Minimized {
            // A thin outline and the hollow mark both signal a restore action.
            self.flat_button(rect, "", action)?;
            rounded(
                self.ctx,
                x + 0.5,
                y + 0.5,
                w - 1.0,
                h - 1.0,
                self.button_radius(),
            );
            color(self.ctx, palette.divider);
            self.ctx.set_line_width(1.0);
            self.ctx.stroke()?;
        } else {
            self.button(rect, "", action, selected)?;
        }
        let compact = w < DockTaskLayout::LABEL_MIN;
        // Compact cells can still distinguish several documents from one app.
        // Reserve a caption below the icon only when the inherited font fits.
        let font_scale =
            INHERITED_FONT.with(|font| font.borrow().1) / DRAW_DENSITY.with(std::cell::Cell::get);
        let caption = compact && w >= 52.0 && h >= 38.0 && 13.0 * font_scale <= h * 0.4;
        let icon_area = if caption { h * 0.6 } else { h };
        let base_icon = (icon_area - 6.0).clamp(1.0, 26.0).min((w - 8.0).max(1.0));
        let max_icon = (icon_area - 2.0)
            .max(base_icon)
            .min((w - 4.0).max(base_icon));
        let icon_size = (base_icon * f64::from(icon_scale)).min(max_icon);
        let lift =
            f64::from(xbar_core::components::DockMagnification::DEFAULT.lift_px(icon_scale, 3.0));
        let ix = x + if compact {
            (w - icon_size) / 2.0
        } else {
            (10.0 - (icon_size - base_icon) * 0.35).max(4.0)
        };
        let iy = (y + (icon_area - icon_size) / 2.0 - lift).max(y + 1.0);
        let class = task
            .class
            .trim()
            .trim_end_matches(".desktop")
            .rsplit('.')
            .next()
            .unwrap_or_default();
        let title = match (task.name.trim(), class) {
            ("", "") => "Window",
            ("", app) => app,
            (name, _) => name,
        };
        app_icon(
            self.ctx,
            task,
            class,
            [ix, iy, icon_size, icon_size],
            selected,
            palette,
        )?;
        let ink = if task.is_minimized {
            palette.muted_ink
        } else {
            palette.button(selected, Interaction::Rest).ink
        };
        color(self.ctx, ink);
        if caption {
            text(
                self.ctx,
                title,
                [x + 4.0, y + icon_area - 1.0, w - 8.0, h - icon_area],
                10.0,
                true,
            )?;
        } else if !compact {
            text(
                self.ctx,
                title,
                [x + base_icon + 17.0, y, w - base_icon - 25.0, h],
                12.0,
                false,
            )?;
        }
        let [mx, my, mw, mh] = mark.bounds(rect.map(|v| v as f32)).map(f64::from);
        let mut ink = match mark {
            DockIndicator::Focused => palette.accent,
            _ => palette.ink,
        };
        if mark != DockIndicator::Focused {
            ink[3] *= 0.84;
        }
        color(self.ctx, ink);
        rounded(self.ctx, mx, my, mw, mh, mh * 0.5);
        if mark == DockIndicator::Minimized {
            self.ctx.set_line_width(1.4);
            self.ctx.stroke()?;
        } else {
            self.ctx.fill()?;
        }
        Ok(())
    }
}

fn color(ctx: &Context, [r, g, b, a]: Color) {
    ctx.set_source_rgba(r.into(), g.into(), b.into(), a.into());
}

fn gradient_stop(gradient: &LinearGradient, offset: f64, [r, g, b, a]: Color) {
    gradient.add_color_stop_rgba(offset, r.into(), g.into(), b.into(), a.into());
}

pub(crate) fn rounded(ctx: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w.max(0.0) / 2.0).min(h.max(0.0) / 2.0);
    ctx.new_sub_path();
    ctx.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    ctx.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    ctx.arc(
        x + r,
        y + h - r,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    ctx.arc(
        x + r,
        y + r,
        r,
        std::f64::consts::PI,
        std::f64::consts::PI * 1.5,
    );
    ctx.close_path();
}

fn text(
    ctx: &Context,
    value: &str,
    [x, y, width, height]: [f64; 4],
    size: f64,
    center: bool,
) -> Result<()> {
    if width <= 0.0 || height <= 0.0 {
        return Ok(());
    }
    // Pango keeps translated labels and non-Latin window titles shaped and
    // ellipsized. Text is never allowed to grow the native surface.
    let layout = pangocairo::functions::create_layout(ctx);
    let (family, scale) = INHERITED_FONT.with(|font| {
        let font = font.borrow();
        (font.0.clone(), font.1)
    });
    let mut font = pango::FontDescription::from_string(&family);
    let density = DRAW_DENSITY.with(std::cell::Cell::get);
    font.set_absolute_size(size * scale / density * f64::from(pango::SCALE));
    layout.set_font_description(Some(&font));
    layout.set_text(value);
    layout.set_single_paragraph_mode(true);
    // A percentage or page destination needs its last digit. Fit short
    // control labels to their slot before falling back to ellipsis for titles.
    if center && value.chars().take(6).count() <= 5 {
        let (tw, th) = layout.pixel_size();
        let fit = (width / f64::from(tw.max(1))).min(height / f64::from(th.max(1)));
        if fit < 1.0 {
            font.set_absolute_size(size * scale / density * fit * f64::from(pango::SCALE));
            layout.set_font_description(Some(&font));
        }
    }
    layout.set_width((width * f64::from(pango::SCALE)).min(f64::from(i32::MAX)) as i32);
    layout.set_ellipsize(pango::EllipsizeMode::End);
    layout.set_alignment(if center {
        pango::Alignment::Center
    } else {
        pango::Alignment::Left
    });
    ctx.save()?;
    ctx.rectangle(x, y, width, height);
    ctx.clip();
    ctx.move_to(x, y + (height - f64::from(layout.pixel_size().1)) * 0.5);
    // Use the shared renderer's Cairo/Pango re-export rather than a second
    // text stack or a dependency on private-use icon glyphs.
    pangocairo::functions::show_layout(ctx, &layout);
    ctx.restore()?;
    Ok(())
}

/// Shared capsule material: a cool translucent tint with a restrained upper
/// highlight. The host supplies the rounded clip and the real desktop backdrop.
pub(crate) fn material(
    ctx: &Context,
    rect: [f64; 4],
    dark: bool,
    tokens: Option<xbar_core::shell_palette::SemanticTokens>,
) -> Result<()> {
    let [x, y, _, h] = rect;
    let base = ShellPalette::for_dark(dark);
    let palette = tokens.map_or(base, |tokens| base.with_tokens(tokens));
    let tint = LinearGradient::new(x, y, x, y + h);
    gradient_stop(&tint, 0.0, palette.sheet_top);
    gradient_stop(&tint, 1.0, palette.sheet_bottom);
    ctx.set_source(&tint)?;
    ctx.paint()?;
    if tokens.is_some_and(|tokens| tokens.glass_quality == 0) {
        return Ok(());
    }
    let sheen = LinearGradient::new(x, y, x, y + h.min(120.0));
    sheen.add_color_stop_rgba(0.0, 1.0, 1.0, 1.0, if dark { 0.06 } else { 0.22 });
    sheen.add_color_stop_rgba(1.0, 1.0, 1.0, 1.0, 0.0);
    ctx.set_source(&sheen)?;
    ctx.paint()?;
    Ok(())
}

fn app_icon(
    ctx: &Context,
    task: &crate::ipc::Task,
    app: &str,
    rect: [f64; 4],
    selected: bool,
    palette: ShellPalette,
) -> Result<()> {
    let [x, y, w, h] = rect;
    use xbar_core::presentation::{ImageSource, NodeId, Rect, Scene, SceneNode, Size, VisualState};
    thread_local! {
        static ICONS: std::cell::RefCell<(xbar_core::app_icon::AppIconResolver,xbar_core::render::cairo::CairoRenderer)> = std::cell::RefCell::new((
            xbar_core::app_icon::AppIconResolver::new(32),
            xbar_core::render::cairo::CairoRenderer::new(pango::FontDescription::from_string("Sans 11"))));
    }
    // Transparent areas in a real icon must show the button, never a letter
    // from an underlying placeholder. Keep the resolver's bounded cache.
    if !task.class.is_empty()
        && let Some(icon) = ICONS.with(|cache| cache.borrow_mut().0.resolve(&task.class).cloned())
    {
        let bounds = Rect::new(x as f32, y as f32, w as f32, h as f32);
        let scene = Scene {
            viewport: Size::new((x + w) as f32, (y + h) as f32),
            clip: bounds,
            hits: vec![],
            nodes: vec![SceneNode::Image {
                id: NodeId::ClientIcon,
                bounds,
                source: ImageSource::from(&icon),
                state: VisualState::default(),
            }],
        };
        return ICONS.with(|cache| cache.borrow().1.render(ctx, &scene));
    }
    // A missing raster is common for SVG-only icon themes. Reuse the
    // launcher's symbols first, then the app name from a reverse-DNS id.
    let app = app.strip_prefix("jwm-").unwrap_or(app);
    let glyph = [
        ("terminal", ">_"),
        ("xterm", ">_"),
        ("files", "▱"),
        ("browser", "◎"),
        ("notes", "clipboard"),
        ("calendar", "▤"),
        ("music", "♫"),
        ("player", "♫"),
    ]
    .into_iter()
    .find(|(name, _)| app.eq_ignore_ascii_case(name));
    if let Some((_, glyph)) = glyph {
        color(ctx, palette.button(selected, Interaction::Rest).ink);
        ctx.save()?;
        ctx.translate(x, y);
        ctx.scale(w / 28.0, h / 28.0);
        symbol(ctx, glyph, [-8.0, -8.0, 44.0, 44.0])?;
        ctx.restore()?;
        return Ok(());
    }
    let ink = palette.button(selected, Interaction::Rest).ink;
    let mut tint = ink;
    tint[3] *= 0.13;
    rounded(ctx, x, y, w, h, w * 0.3);
    color(ctx, tint);
    ctx.fill()?;
    color(ctx, ink);
    let initial = app
        .chars()
        .chain(task.name.chars())
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "□".into());
    text(ctx, &initial, rect, 14.0, true)
}

/// Small vector symbols stay crisp at any scale without private-use fonts.
fn symbol(ctx: &Context, label: &str, rect: [f64; 4]) -> Result<bool> {
    if !matches!(
        label,
        "▦" | "▱"
            | ">_"
            | "◎"
            | "♫"
            | "♧"
            | "☼"
            | "⚙"
            | "▣"
            | "▤"
            | "◐"
            | "activity"
            | "⌕"
            | "▶"
            | "Ⅱ"
            | "+"
            | "speaker"
            | "mute"
            | "clipboard"
            | "previous"
            | "next"
            | "⌨"
            | "agents"
    ) {
        return Ok(false);
    }
    let [x, y, w, h] = rect;
    // Cairo save/restore does not isolate paths. Text leaves a current point,
    // which an initial arc would otherwise connect to the icon with a line.
    ctx.new_path();
    ctx.save()?;
    ctx.translate(x + w / 2.0, y + h / 2.0);
    let scale = (w.min(h) / 44.0).min(1.0);
    ctx.scale(scale, scale);
    ctx.set_line_width(1.8);
    ctx.set_line_cap(cairo::LineCap::Round);
    ctx.set_line_join(cairo::LineJoin::Round);
    match label {
        "agents" => {
            rounded(ctx, -10.0, -10.0, 20.0, 14.0, 3.0);
            ctx.stroke()?;
            ctx.move_to(0.0, -10.0);
            ctx.line_to(0.0, -14.0);
            ctx.stroke()?;
            for x in [-4.0, 4.0] {
                ctx.arc(x, -4.0, 1.3, 0.0, std::f64::consts::TAU);
                ctx.fill()?;
            }
        }
        "⌨" => {
            rounded(ctx, -12.0, -8.0, 24.0, 16.0, 2.5);
            ctx.stroke()?;
            for y in [-3.5, 1.0] {
                for x in [-7.5, -2.5, 2.5, 7.5] {
                    ctx.rectangle(x - 0.8, y - 0.8, 1.6, 1.6);
                    ctx.fill()?;
                }
            }
            ctx.move_to(-5.0, 5.0);
            ctx.line_to(5.0, 5.0);
            ctx.stroke()?;
        }
        "▦" => {
            for (x, y) in [(-8.0, -8.0), (2.0, -8.0), (-8.0, 2.0), (2.0, 2.0)] {
                rounded(ctx, x, y, 6.0, 6.0, 1.6);
                ctx.stroke()?;
            }
        }
        "▱" => {
            ctx.set_source_rgb(0.08, 0.49, 1.0);
            rounded(ctx, -11.0, -6.0, 22.0, 16.0, 3.0);
            ctx.fill()?;
            rounded(ctx, -11.0, -9.0, 10.0, 7.0, 2.0);
            ctx.fill()?;
            ctx.set_source_rgba(0.66, 0.86, 1.0, 0.85);
            ctx.move_to(-8.0, -3.0);
            ctx.line_to(8.0, -3.0);
            ctx.stroke()?;
        }
        ">_" => {
            ctx.set_source_rgb(0.05, 0.11, 0.23);
            rounded(ctx, -12.0, -11.0, 24.0, 22.0, 5.0);
            ctx.fill()?;
            ctx.set_source_rgb(1.0, 1.0, 1.0);
            ctx.move_to(-7.0, -5.0);
            ctx.line_to(-2.0, 0.0);
            ctx.line_to(-7.0, 5.0);
            ctx.move_to(1.0, 5.0);
            ctx.line_to(7.0, 5.0);
            ctx.stroke()?;
        }
        "◎" => {
            ctx.set_source_rgb(0.08, 0.48, 1.0);
            ctx.arc(0.0, 0.0, 9.0, 0.0, std::f64::consts::TAU);
            ctx.fill()?;
            ctx.set_source_rgb(1.0, 0.48, 0.12);
            ctx.set_line_width(5.0);
            ctx.arc(0.0, 0.0, 9.0, -2.5, 2.5);
            ctx.stroke()?;
        }
        "♫" => {
            ctx.move_to(-5.0, 6.0);
            ctx.line_to(-5.0, -7.0);
            ctx.line_to(7.0, -10.0);
            ctx.line_to(7.0, 3.0);
            ctx.stroke()?;
            ctx.arc(-8.0, 7.0, 3.5, 0.0, std::f64::consts::TAU);
            ctx.fill()?;
            ctx.arc(4.0, 4.0, 3.5, 0.0, std::f64::consts::TAU);
            ctx.fill()?;
        }
        "♧" => {
            ctx.move_to(-9.0, 6.0);
            ctx.line_to(-7.0, 3.0);
            ctx.line_to(-7.0, -2.0);
            ctx.curve_to(-7.0, -12.0, 7.0, -12.0, 7.0, -2.0);
            ctx.line_to(7.0, 3.0);
            ctx.line_to(9.0, 6.0);
            ctx.close_path();
            ctx.stroke()?;
            ctx.arc(0.0, 9.0, 2.0, 0.0, std::f64::consts::PI);
            ctx.stroke()?;
        }
        "speaker" | "mute" => {
            ctx.move_to(-10.0, -4.0);
            ctx.line_to(-4.0, -4.0);
            ctx.line_to(2.0, -9.0);
            ctx.line_to(2.0, 9.0);
            ctx.line_to(-4.0, 4.0);
            ctx.line_to(-10.0, 4.0);
            ctx.close_path();
            ctx.stroke()?;
            if label == "mute" {
                ctx.move_to(7.0, -4.0);
                ctx.line_to(13.0, 4.0);
                ctx.move_to(13.0, -4.0);
                ctx.line_to(7.0, 4.0);
                ctx.stroke()?;
            } else {
                for r in [7.0, 11.0] {
                    ctx.arc(1.0, 0.0, r, -0.8, 0.8);
                    ctx.stroke()?;
                }
            }
        }
        "⚙" => {
            for n in 0..32 {
                let angle = f64::from(n) * std::f64::consts::TAU / 32.0;
                let radius = if n % 4 == 1 || n % 4 == 2 { 11.0 } else { 8.5 };
                let (x, y) = (radius * angle.cos(), radius * angle.sin());
                if n == 0 {
                    ctx.move_to(x, y);
                } else {
                    ctx.line_to(x, y);
                }
            }
            ctx.close_path();
            ctx.stroke()?;
            ctx.arc(0.0, 0.0, 3.5, 0.0, std::f64::consts::TAU);
            ctx.stroke()?;
        }
        "clipboard" => {
            rounded(ctx, -8.0, -8.0, 16.0, 19.0, 2.5);
            ctx.stroke()?;
            rounded(ctx, -4.0, -11.0, 8.0, 5.0, 1.5);
            ctx.fill()?;
            ctx.move_to(-4.0, -1.0);
            ctx.line_to(4.0, -1.0);
            ctx.move_to(-4.0, 4.0);
            ctx.line_to(2.0, 4.0);
            ctx.stroke()?;
        }
        "previous" | "next" => {
            if label == "next" {
                ctx.scale(-1.0, 1.0);
            }
            ctx.move_to(5.0, -7.0);
            ctx.line_to(-4.0, 0.0);
            ctx.line_to(5.0, 7.0);
            ctx.close_path();
            ctx.fill()?;
            ctx.move_to(-8.0, -7.0);
            ctx.line_to(-8.0, 7.0);
            ctx.stroke()?;
        }
        "☼" => {
            ctx.arc(0.0, 0.0, 4.0, 0.0, std::f64::consts::TAU);
            ctx.stroke()?;
            for n in 0..8 {
                let angle = f64::from(n) * std::f64::consts::FRAC_PI_4;
                ctx.move_to(angle.cos() * 7.0, angle.sin() * 7.0);
                ctx.line_to(angle.cos() * 10.0, angle.sin() * 10.0);
                ctx.stroke()?;
            }
        }
        "▣" => {
            rounded(ctx, -10.0, -8.0, 20.0, 14.0, 2.0);
            ctx.stroke()?;
            ctx.move_to(0.0, 6.0);
            ctx.line_to(0.0, 10.0);
            ctx.move_to(-5.0, 10.0);
            ctx.line_to(5.0, 10.0);
            ctx.stroke()?;
        }
        "▤" => {
            rounded(ctx, -9.0, -9.0, 18.0, 19.0, 3.0);
            ctx.stroke()?;
            ctx.move_to(-9.0, -3.0);
            ctx.line_to(9.0, -3.0);
            ctx.move_to(-4.0, -12.0);
            ctx.line_to(-4.0, -6.0);
            ctx.move_to(4.0, -12.0);
            ctx.line_to(4.0, -6.0);
            ctx.stroke()?;
            for (x, y) in [(-4.0, 1.0), (3.0, 1.0), (-4.0, 6.0), (3.0, 6.0)] {
                ctx.rectangle(x, y, 2.0, 2.0);
                ctx.fill()?;
            }
        }
        "◐" => {
            ctx.arc(0.0, 0.0, 9.0, 0.0, std::f64::consts::TAU);
            ctx.stroke()?;
            ctx.arc(
                0.0,
                0.0,
                8.0,
                std::f64::consts::FRAC_PI_2,
                std::f64::consts::PI * 1.5,
            );
            ctx.close_path();
            ctx.fill()?;
        }
        "activity" => {
            ctx.move_to(-12.0, 0.0);
            for (x, y) in [
                (-6.0, 0.0),
                (-2.0, -10.0),
                (3.0, 10.0),
                (7.0, 0.0),
                (12.0, 0.0),
            ] {
                ctx.line_to(x, y);
            }
            ctx.stroke()?;
        }
        "⌕" => {
            ctx.arc(-2.0, -2.0, 6.5, 0.0, std::f64::consts::TAU);
            ctx.stroke()?;
            ctx.move_to(3.0, 3.0);
            ctx.line_to(10.0, 10.0);
            ctx.stroke()?;
        }
        "▶" => {
            ctx.move_to(-5.0, -9.0);
            ctx.line_to(9.0, 0.0);
            ctx.line_to(-5.0, 9.0);
            ctx.close_path();
            ctx.fill()?;
        }
        "Ⅱ" => {
            rounded(ctx, -7.0, -8.0, 4.0, 16.0, 1.5);
            ctx.fill()?;
            rounded(ctx, 3.0, -8.0, 4.0, 16.0, 1.5);
            ctx.fill()?;
        }
        _ => {
            ctx.move_to(-8.0, 0.0);
            ctx.line_to(8.0, 0.0);
            ctx.move_to(0.0, -8.0);
            ctx.line_to(0.0, 8.0);
            ctx.stroke()?;
        }
    }
    ctx.restore()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xbar_core::edge_shell::{EdgeReveal, RevealMode};
    use xbar_core::{BarEdge, BarPlacement, TagId};

    #[test]
    fn control_feedback_is_visible_without_moving_the_click_target() {
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        for dark in [false, true] {
            for selected in [false, true] {
                let mut frames = Vec::new();
                for state in 0..3 {
                    let mut surface =
                        cairo::ImageSurface::create(cairo::Format::ARgb32, 64, 64).unwrap();
                    let ctx = Context::new(&surface).unwrap();
                    let mut panel = panel(BarEdge::Left, 0);
                    panel.hovered = (state > 0).then_some(0);
                    let action = Action::Files;
                    let rect = [8.0, 8.0, 44.0, 44.0];
                    if state == 2 {
                        panel.pressed = Some(Hit {
                            rect,
                            action: action.clone(),
                            slider: None,
                            enabled: true,
                            slider_value: None,
                        });
                    }
                    Painter {
                        ctx: &ctx,
                        panel: &mut panel,
                        snapshot: &snapshot,
                        tasks: &[],
                        dark,
                        tokens: None,
                        agents: None,
                    }
                    .button(rect, "", action.clone(), selected)
                    .unwrap();
                    assert_eq!(panel.hits.len(), 1);
                    assert_eq!(panel.hits[0].rect, rect);
                    assert_eq!(panel.hits[0].action, action);
                    drop(ctx);
                    surface.flush();
                    frames.push(surface.data().unwrap().to_vec());
                }
                assert_ne!(
                    frames[0], frames[1],
                    "missing hover: dark={dark}, selected={selected}"
                );
                assert_ne!(
                    frames[1], frames[2],
                    "missing press: dark={dark}, selected={selected}"
                );
            }
        }
    }

    fn panel(edge: BarEdge, offset: usize) -> Panel {
        Panel {
            task_offset: offset,
            agents_expanded: false,
            edge,
            window: 0,
            sensor: 0,
            sensor_rect: BarPlacement {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            mapped: true,
            sensor_mapped: false,
            applied_mode: None,
            gc: 0,
            back_buffer: None,
            reveal: EdgeReveal::new(RevealMode::Always),
            placement: BarPlacement {
                x: 0,
                y: 0,
                width: 800,
                height: 88,
            },
            hits: vec![],
            hovered: None,
            dock: Default::default(),
            pressed: None,
        }
    }

    #[test]
    fn compact_rails_keep_distinct_controls_and_correct_scroll_targets() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 720).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.monitor = xbar_core::MonitorId(3);
        snapshot.active_tag = TagId::new(4); // stale single selection
        snapshot.tags[0].selected = true;
        snapshot.tags[1].urgent = true;
        snapshot.audio.volume_percent = Some(xbar_core::Percent::from_whole(0).unwrap());
        snapshot.brightness.percent = Some(xbar_core::Percent::from_whole(100).unwrap());
        let workspace = |i| UserAction::ViewTagOn {
            tag: TagId::new(i).unwrap(),
            monitor: snapshot.monitor,
        };
        for edge in [BarEdge::Left, BarEdge::Right] {
            for density in [0.8, 1., 1.25] {
                for height in [103., 141., 264., 456., 548., 680.] {
                    let mut panel = panel(edge, 0);
                    panel.agents_expanded = true;
                    let dark = density != 1.;
                    let mut tokens = ShellPalette::for_dark(dark).tokens();
                    tokens.density = density;
                    tokens.radius = 4.;
                    tokens.accent = [0.9, 0.8, 0.7, 1.];
                    Painter {
                        ctx: &ctx,
                        panel: &mut panel,
                        snapshot: &snapshot,
                        tasks: &[],
                        dark,
                        tokens: Some(tokens),
                        agents: Some(Default::default()),
                    }
                    .draw_with_keyboard(12., 0., 66., height, false)
                    .unwrap();
                    for (i, hit) in panel.hits.iter().enumerate() {
                        let [x, y, w, h] = hit.rect;
                        assert!(w > 0. && h > 0. && x >= 12. && x + w <= 78.001);
                        assert!(
                            y >= 0. && y + h <= height + 0.001,
                            "{edge:?} {height} {density} {hit:?}"
                        );
                        for prior in &panel.hits[..i] {
                            let [px, py, pw, ph] = prior.rect;
                            assert!(
                                py + ph <= y + 0.001 || (py == y && px + pw <= x + 0.001),
                                "{edge:?} {height} {density} overlap or out of order: {prior:?} {hit:?}"
                            );
                        }
                    }
                    if height < 456. {
                        continue;
                    }
                    if edge == BarEdge::Left {
                        let first = panel
                            .hits
                            .iter()
                            .find(|hit| hit.action == Action::Model(workspace(0)))
                            .unwrap();
                        assert_eq!(first.scroll_action(&snapshot, 5), Some(workspace(8)));
                        assert_eq!(first.scroll_action(&snapshot, -5), Some(workspace(1)));
                        assert_eq!(first.scroll_action(&snapshot, 0), None);
                        if let Some(second) = panel
                            .hits
                            .iter()
                            .find(|h| h.rect[1] == first.rect[1] && h.rect[0] > first.rect[0])
                        {
                            let x = (first.rect[0] + first.rect[2] + second.rect[0]) / 2.;
                            let y = first.rect[1] + first.rect[3] / 2.;
                            assert_eq!(panel.hover_index(x, y, Some(tokens)), None);
                            assert_eq!(
                                panel
                                    .scroll_hit(x, y, Some(tokens))
                                    .unwrap()
                                    .scroll_action(&snapshot, 5),
                                Some(workspace(8))
                            );
                        }
                    } else {
                        let sliders: Vec<_> = panel
                            .hits
                            .iter()
                            .filter(|hit| hit.slider.is_some())
                            .collect();
                        assert_eq!(sliders.len(), 2);
                        assert_eq!(sliders[0].rect[3], sliders[1].rect[3]);
                        for slider in &sliders {
                            let [x, y, w, h] = slider.rect;
                            for cy in [
                                y - 18.0 * f64::from(density),
                                y + h + 12.0 * f64::from(density),
                            ] {
                                assert!(!slider.contains(x + w / 2., cy));
                                assert_eq!(
                                    panel.scroll_hit(x + w / 2., cy, Some(tokens)),
                                    Some(*slider)
                                );
                            }
                        }
                        assert_eq!(
                            sliders[1].scroll_action(&snapshot, 5),
                            Some(UserAction::AdjustBrightness(5))
                        );
                        let mute = panel
                            .hits
                            .iter()
                            .find(|hit| hit.action == Action::Model(UserAction::ToggleMute))
                            .unwrap();
                        assert!(!sliders[0].same_control(mute));
                        let (_, y, h) = sliders[0].slider.unwrap();
                        panel.pressed = Some(sliders[0].clone());
                        assert!(panel.scroll_hit(45., y + h / 2., Some(tokens)).is_none());
                        for (p, percent) in [(0.25, 75), (-0.5, 100), (1.5, 0)] {
                            assert_eq!(
                                panel.drag_level(y + h * p, false),
                                Some(Action::Level {
                                    audio: true,
                                    percent
                                })
                            );
                            assert_eq!(panel.drag_level(y + h * p, false), None);
                            assert_eq!(
                                panel
                                    .pressed
                                    .as_ref()
                                    .unwrap()
                                    .slider_value
                                    .unwrap()
                                    .rounded(),
                                percent as u8
                            );
                        }
                        panel.hits.retain(|hit| hit.slider.is_none());
                        panel.validate_press();
                        assert!(panel.pressed.is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn scaled_dock_press_and_restore_use_the_painted_physical_slot() {
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.minimized_windows.push(xbar_core::MinimizedWindow {
            token: xbar_core::WindowToken(42),
            ..Default::default()
        });
        let task = crate::ipc::Task {
            id: 42,
            incarnation: 3,
            name: "Editor".into(),
            class: String::new(),
            monitor: 0,
            is_focused: false,
            is_minimized: true,
            is_dock: false,
            is_desktop: false,
            is_swallowed: false,
        };
        for density in [0.8, 1.25] {
            let mut panel = panel(BarEdge::Bottom, 0);
            panel.placement.x = -1050;
            panel.placement.y = 750;
            let mut tokens = ShellPalette::LIGHT.tokens();
            tokens.density = density;
            let draw = |panel: &mut Panel| {
                panel.hits.clear();
                let mut surface =
                    cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 64).unwrap();
                Painter {
                    ctx: &Context::new(&surface).unwrap(),
                    panel,
                    snapshot: &snapshot,
                    tasks: std::slice::from_ref(&task),
                    dark: false,
                    tokens: Some(tokens),
                    agents: None,
                }
                .draw(0., 0., 800., 64.)
                .unwrap();
                surface.data().unwrap().to_vec()
            };
            let frame = draw(&mut panel);
            let hit = panel
                .hits
                .iter()
                .find(|hit| matches!(hit.action, Action::Model(UserAction::RestoreWindow { .. })))
                .unwrap()
                .clone();
            let Action::Model(UserAction::RestoreWindow { geometry, .. }) = hit.action else {
                unreachable!()
            };
            let [x, y, w, h] = hit.rect;
            assert_eq!(
                geometry,
                xbar_core::DockItemGeometry::new(
                    -1050 + x.round() as i32,
                    750 + y.round() as i32,
                    w.round() as u32,
                    h.round() as u32
                )
            );
            let hits = panel.hits.clone();
            panel.pressed = Some(hit);
            assert_ne!(frame, draw(&mut panel));
            assert_eq!(panel.hits, hits);
            // A restore must expire even before a fresh buffer is available.
            panel.invalidate_projection_press(false);
            assert!(panel.pressed.is_none());
        }
    }

    #[test]
    fn translated_dock_hits_follow_the_button_and_wait_to_preview() {
        use std::time::{Duration, Instant};
        use xbar_core::edge_shell::EdgeShellConfig;

        let mut panel = panel(BarEdge::Bottom, 0);
        panel.reveal = EdgeReveal::new(RevealMode::Hover);
        let preview = super::super::Preview {
            window: xbar_core::WindowToken(42),
            session: 10,
            generation: 12,
            geometry: xbar_core::DockItemGeometry::new(40, 12, 32, 24),
        };
        panel.hits.push(Hit {
            rect: [40., 12., 32., 24.],
            enabled: true,
            slider: None,
            slider_value: None,
            action: Action::Model(preview.action(true, false)),
        });
        let now = Instant::now();
        let config = EdgeShellConfig::default();
        panel.reveal.enter(now, &config);
        let start = panel.reveal.deadline().unwrap();
        panel.reveal.tick_animated(start, 200);
        panel
            .reveal
            .tick_animated(start + Duration::from_millis(100), 200);
        // Halfway through, the icon is 44 physical pixels below its anchor.
        let (x, y) = panel.local(56, 68);
        assert!(panel.hits[0].contains(x, y));
        let (x, y) = panel.local(56, 24);
        assert!(!panel.hits[0].contains(x, y));
        panel.hovered = Some(0);
        assert_eq!(panel.hover_preview(), None);
        panel
            .reveal
            .tick_animated(start + Duration::from_millis(200), 200);
        assert_eq!(panel.hover_preview(), Some(preview));
        panel.reveal.dismiss();
        assert_eq!(panel.hover_preview(), None);
        assert_eq!(Panel::motion_ms(None), 0);
    }

    #[test]
    fn agent_section_is_collapsed_by_default_and_opens_only_the_canonical_picker() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 100, 900).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        let mut panel = panel(BarEdge::Left, 0);
        let summary = xbar_core::agent_summary::AgentSummary {
            available: true,
            picker_available: true,
            running: 2,
            waiting: 1,
            total: 3,
            ..Default::default()
        };
        Painter {
            ctx: &ctx,
            panel: &mut panel,
            snapshot: &snapshot,
            tasks: &[],
            dark: false,
            tokens: None,
            agents: Some(summary),
        }
        .draw(0.0, 0.0, 66.0, 800.0)
        .unwrap();
        assert!(
            panel
                .hits
                .iter()
                .any(|hit| hit.action == Action::ToggleAgents)
        );
        let open = Action::Model(UserAction::OpenShellHub(ShellRoute::AgentSessions));
        assert!(!panel.hits.iter().any(|hit| hit.action == open));
        panel.agents_expanded = true;
        panel.hits.clear();
        Painter {
            ctx: &ctx,
            panel: &mut panel,
            snapshot: &snapshot,
            tasks: &[],
            dark: false,
            tokens: None,
            agents: Some(summary),
        }
        .draw(0.0, 0.0, 66.0, 800.0)
        .unwrap();
        assert_eq!(
            panel.hits.iter().filter(|hit| hit.action == open).count(),
            1
        );
    }

    #[test]
    fn density_scales_visual_controls_and_their_actual_pointer_regions_together() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 100, 800).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        let mut widths = Vec::new();
        for density in [1.0, 0.8, 1.2] {
            let mut panel = panel(BarEdge::Left, 0);
            let mut tokens = ShellPalette::LIGHT.tokens();
            tokens.density = density;
            Painter {
                ctx: &ctx,
                panel: &mut panel,
                snapshot: &snapshot,
                tasks: &[],
                dark: false,
                tokens: Some(tokens),
                agents: None,
            }
            .draw_with_keyboard(0.0, 0.0, 66.0, 680.0, false)
            .unwrap();
            let first = &panel.hits[0];
            widths.push(first.rect[2]);
            assert!(first.contains(
                first.rect[0] + first.rect[2] / 2.0,
                first.rect[1] + first.rect[3] / 2.0
            ));
            for hit in &panel.hits {
                let [x, y, w, h] = hit.rect;
                assert!(
                    x >= 0.0 && y >= 0.0 && x + w <= 66.001 && y + h <= 680.001,
                    "{density}: {:?}",
                    hit.rect
                );
            }
        }
        assert!(
            widths[1] < widths[0],
            "compact density uses smaller pointer targets in the same surface"
        );
    }

    #[test]
    fn explicit_keyboard_control_has_a_distinct_hit_region() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 1400, 800).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        for (edge, w, h) in [
            (BarEdge::Left, 66.0, 680.0),
            (BarEdge::Right, 66.0, 720.0),
            (BarEdge::Bottom, 1344.0, 64.0),
        ] {
            let mut panel = panel(edge, 0);
            Painter {
                ctx: &ctx,
                panel: &mut panel,
                snapshot: &snapshot,
                tasks: &[],
                dark: true,
                tokens: None,
                agents: None,
            }
            .draw_with_keyboard(0.0, 0.0, w, h, true)
            .unwrap();
            let keyboard = panel
                .hits
                .iter()
                .find(|hit| hit.action == Action::KeyboardMode)
                .unwrap();
            assert!(keyboard.enabled);
            let [x, y, width, height] = keyboard.rect;
            assert!(x >= 0.0 && y >= 0.0 && x + width <= w && y + height <= h);
            for hit in &panel.hits {
                if hit.action == Action::KeyboardMode {
                    continue;
                }
                let [hx, hy, hw, hh] = hit.rect;
                assert!(x + width <= hx || hx + hw <= x || y + height <= hy || hy + hh <= y);
            }
        }
    }

    #[test]
    fn hide_control_has_its_own_space_on_every_edge() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 1400, 800).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        for (edge, w, h) in [
            (BarEdge::Left, 66.0, 680.0),
            (BarEdge::Right, 66.0, 720.0),
            (BarEdge::Bottom, 1344.0, 64.0),
            (BarEdge::Left, 20.0, 50.0),
            (BarEdge::Bottom, 50.0, 20.0),
        ] {
            let mut panel = panel(edge, 0);
            Painter {
                ctx: &ctx,
                panel: &mut panel,
                snapshot: &snapshot,
                tasks: &[],
                dark: false,
                tokens: None,
                agents: None,
            }
            .draw(0.0, 0.0, w, h)
            .unwrap();
            let hides: Vec<_> = panel
                .hits
                .iter()
                .filter(|hit| hit.action == Action::HidePanel)
                .collect();
            assert_eq!(hides.len(), 1);
            let [x, y, width, height] = hides[0].rect;
            assert!(x >= 0.0 && y >= 0.0 && x + width <= w && y + height <= h);
            assert!(hides[0].contains(x + width / 2.0, y + height / 2.0));
            for hit in &panel.hits {
                if hit.action == Action::HidePanel {
                    continue;
                }
                let [hx, hy, hw, hh] = hit.rect;
                assert!(
                    x + width <= hx || hx + hw <= x || y + height <= hy || hy + hh <= y,
                    "hide control overlaps {:?} on {edge:?}",
                    hit.action
                );
            }
        }
    }

    #[test]
    fn level_grip_ends_select_exact_limits_without_hitting_the_icon() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 656).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.audio.volume_percent = Some(xbar_core::Percent::from_whole(100).unwrap());
        snapshot.audio.muted = true;
        snapshot.brightness.percent = Some(xbar_core::Percent::from_whole(0).unwrap());
        for density in [0.8, 1.0, 1.25] {
            let mut panel = panel(BarEdge::Right, 0);
            let mut tokens = ShellPalette::DARK.tokens();
            tokens.density = density;
            tokens.accent = [0.95, 0.78, 0.5, 1.];
            Painter {
                ctx: &ctx,
                panel: &mut panel,
                snapshot: &snapshot,
                tasks: &[],
                dark: true,
                tokens: Some(tokens),
                agents: None,
            }
            .draw_with_keyboard(12., 0., 66., 504., false)
            .unwrap();
            let mut count = 0;
            for index in 0..panel.hits.len() {
                let Some((audio, top, length)) = panel.hits[index].slider else {
                    continue;
                };
                count += 1;
                let [x, _, w, _] = panel.hits[index].rect;
                let margin = 4.7 * f64::from(density);
                for (y, percent) in [(top - margin, 100), (top + length + margin, 0)] {
                    // The clickable part of the grip extends past the scale
                    // even when the pointer lands on its outline.
                    let hit = panel
                        .hits
                        .iter()
                        .find(|hit| hit.contains(x + w / 2., y))
                        .unwrap();
                    assert_eq!(hit, &panel.hits[index]);
                    panel.pressed = Some(hit.clone());
                    assert_eq!(
                        panel.drag_level(y, true),
                        Some(Action::Level { audio, percent })
                    );
                }
            }
            assert_eq!(count, 2);
        }
    }

    #[test]
    fn unavailable_sliders_remain_visible_diagnostics_without_input_targets() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 656).unwrap();
        let ctx = Context::new(&surface).unwrap();
        for available in [false, true] {
            let mut snapshot = xbar_core::model::BarModel::default().snapshot();
            let value = available.then(|| xbar_core::Percent::from_whole(42).unwrap());
            snapshot.audio.volume_percent = value;
            snapshot.brightness.percent = value;
            let mut panel = panel(BarEdge::Right, 0);
            Painter {
                ctx: &ctx,
                panel: &mut panel,
                snapshot: &snapshot,
                tasks: &[],
                dark: false,
                tokens: None,
                agents: None,
            }
            .right(12.0, 0.0, 66.0, 656.0)
            .unwrap();
            let sliders: Vec<_> = panel
                .hits
                .iter()
                .filter(|hit| hit.slider.is_some())
                .collect();
            assert_eq!(sliders.len(), 2);
            for hit in sliders {
                assert_eq!(hit.enabled, available);
                assert_eq!(hit.slider_value, value);
                let [x, y, w, h] = hit.rect;
                assert_eq!(hit.contains(x + w / 2.0, y + h / 2.0), available);
                for cy in [y - 16., y + h + 10.] {
                    assert_eq!(
                        panel
                            .scroll_hit(x + w / 2., cy, None)
                            .is_some_and(|h| h.slider.is_some()),
                        available
                    );
                }
            }
        }
    }

    #[test]
    fn single_level_rail_prefers_an_available_device_over_the_shortcut() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 176).unwrap();
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.audio.volume_percent = None;
        snapshot.brightness.percent = Some(xbar_core::Percent::from_whole(73).unwrap());
        let mut panel = panel(BarEdge::Right, 0);
        Painter {
            ctx: &Context::new(&surface).unwrap(),
            panel: &mut panel,
            snapshot: &snapshot,
            tasks: &[],
            dark: false,
            tokens: None,
            agents: None,
        }
        .right(12., 0., 66., 176.)
        .unwrap();
        let slider = panel.hits.iter().find(|hit| hit.slider.is_some()).unwrap();
        assert_eq!(
            slider.scroll_action(&snapshot, 5),
            Some(UserAction::AdjustBrightness(5))
        );
    }

    #[test]
    fn workspace_grid_routes_each_direct_destination_on_its_monitor() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 680).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.monitor = xbar_core::MonitorId(2);
        snapshot.active_tag = TagId::new(8);
        for (height, density) in [(576., 1.), (504., 0.8)] {
            let dark = density == 1.;
            let mut tokens = ShellPalette::for_dark(dark).tokens();
            tokens.density = density;
            let mut panel = panel(BarEdge::Left, 0);
            panel.agents_expanded = true;
            Painter {
                ctx: &ctx,
                panel: &mut panel,
                snapshot: &snapshot,
                tasks: &[],
                dark,
                tokens: Some(tokens),
                agents: Some(Default::default()),
            }
            .draw_with_keyboard(12., 0., 66., height, false)
            .unwrap();
            let grid = &panel.hits[8..panel.hits.len() - 2];
            assert_eq!(grid.len(), 9);
            for (index, hit) in grid.iter().enumerate() {
                let [x, y, w, h] = hit.rect;
                assert!(w >= 28. && h >= 28. * f64::from(density));
                assert_eq!(
                    panel
                        .hits
                        .iter()
                        .find(|target| target.contains(x + w / 2., y + h / 2.)),
                    Some(hit)
                );
                assert_eq!(
                    hit.action,
                    Action::Model(UserAction::ViewTagOn {
                        tag: TagId::new(index).unwrap(),
                        monitor: snapshot.monitor,
                    })
                );
                if index % 2 == 1 {
                    assert_eq!(grid[index - 1].rect[1], y);
                    assert!(grid[index - 1].rect[0] + grid[index - 1].rect[2] < x);
                } else if index > 0 {
                    assert!(grid[index - 1].rect[1] + grid[index - 1].rect[3] < y);
                }
            }
            assert!((grid[8].rect[0] + grid[8].rect[2] / 2. - 45.).abs() < 0.01);
            assert_eq!(
                grid[5].scroll_action(&snapshot, -5),
                Some(UserAction::ViewTagOn {
                    tag: TagId::new(0).unwrap(),
                    monitor: snapshot.monitor,
                })
            );
        }
    }

    #[test]
    fn left_pager_keeps_direction_monitor_and_keyboard_order_across_pages() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 680).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.monitor = xbar_core::MonitorId(3);
        let mut previous_rect = None;
        for (index, destinations) in [
            (1, [0, 1, 2, 6, 3]),
            (4, [3, 4, 5, 0, 6]),
            (8, [6, 7, 8, 3, 0]),
        ] {
            snapshot.active_tag = TagId::new(index);
            let mut panel = panel(BarEdge::Left, 0);
            Painter {
                ctx: &ctx,
                panel: &mut panel,
                snapshot: &snapshot,
                tasks: &[],
                dark: false,
                tokens: None,
                agents: None,
            }
            .draw_with_keyboard(12., 0., 60., 680., false)
            .unwrap();
            let hits = &panel.hits[panel.hits.len() - 7..];
            for (hit, target) in hits.iter().zip(destinations) {
                assert!(hit.enabled);
                assert_eq!(
                    hit.action,
                    Action::Model(UserAction::ViewTagOn {
                        tag: TagId::new(target).unwrap(),
                        monitor: snapshot.monitor,
                    })
                );
            }
            assert_eq!(hits[5].action, Action::HidePanel);
            assert_eq!(hits[6].action, Action::KeyboardMode);
            if let Some(rect) = previous_rect.replace(hits[3].rect) {
                assert_eq!(rect, hits[3].rect);
            }
        }
    }

    #[test]
    fn compact_left_shows_hidden_urgency_without_moving_agent_or_workspace_hits() {
        for dark in [false, true] {
            for count in [9, 32] {
                let render = |urgent, expanded| {
                    let mut snapshot = xbar_core::BarModel::new(xbar_core::model::ModelConfig {
                        tag_count: count,
                        ..Default::default()
                    })
                    .unwrap()
                    .snapshot();
                    snapshot.tags.last_mut().unwrap().urgent = urgent;
                    let mut panel = panel(BarEdge::Left, 0);
                    panel.agents_expanded = expanded;
                    let mut surface =
                        cairo::ImageSurface::create(cairo::Format::ARgb32, 90, 504).unwrap();
                    let ctx = Context::new(&surface).unwrap();
                    Painter {
                        ctx: &ctx,
                        panel: &mut panel,
                        snapshot: &snapshot,
                        tasks: &[],
                        dark,
                        tokens: Some(ShellPalette::for_dark(dark).tokens()),
                        agents: Some(xbar_core::agent_summary::AgentSummary {
                            available: true,
                            running: 312,
                            waiting: 102,
                            total: 414,
                            ..Default::default()
                        }),
                    }
                    .draw_with_keyboard(12., 0., 66., 504., false)
                    .unwrap();
                    drop(ctx);
                    let pixels = surface.data().unwrap().to_vec();
                    (panel.hits, pixels)
                };
                let (rest, plain) = render(false, false);
                let (urgent, marked) = render(true, false);
                assert_eq!(rest, urgent);
                assert_ne!(plain, marked, "off-page urgent workspace with {count} tags");
                let (expanded, _) = render(true, true);
                assert_eq!(rest[5].action, Action::MediaOpen);
                assert_eq!(rest[6].action, Action::ToggleAgents);
                assert!(rest[6].same_control(&expanded[6]));
                assert_eq!(
                    expanded[7].action,
                    Action::Model(UserAction::OpenShellHub(ShellRoute::AgentSessions))
                );
                assert!(!expanded[7].enabled);
            }
        }
    }

    #[test]
    fn four_row_workspace_pages_keep_all_tags_reachable() {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 84, 680).unwrap();
        let ctx = Context::new(&surface).unwrap();
        for count in [1, 4, 9, 32] {
            let mut snapshot = xbar_core::model::BarModel::new(xbar_core::model::ModelConfig {
                tag_count: count,
                ..Default::default()
            })
            .unwrap()
            .snapshot();
            snapshot.active_tag = TagId::new(0);
            let mut seen = std::collections::BTreeSet::new();
            for _ in 0..32 {
                let mut panel = panel(BarEdge::Left, 0);
                Painter {
                    ctx: &ctx,
                    panel: &mut panel,
                    snapshot: &snapshot,
                    tasks: &[],
                    dark: false,
                    tokens: None,
                    agents: None,
                }
                .left(12.0, 0.0, 60.0, 540.0)
                .unwrap();
                let mut rows: Vec<_> = panel
                    .hits
                    .iter()
                    .filter_map(|hit| match &hit.action {
                        Action::Model(UserAction::ViewTagOn { tag, .. }) => Some(tag.index()),
                        _ => None,
                    })
                    .collect();
                let next = (count > 4).then(|| rows.pop().unwrap());
                assert!(rows.len() <= 4);
                seen.extend(rows);
                let Some(next) = next else { break };
                snapshot.active_tag = TagId::new(next);
            }
            assert_eq!(seen.len(), count);
        }
    }

    #[test]
    fn bottom_layout_has_real_transport_actions_and_fits_short_capsule() {
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 1024, 64).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let mut panel = panel(BarEdge::Bottom, 0);
        Painter {
            ctx: &ctx,
            panel: &mut panel,
            snapshot: &snapshot,
            tasks: &[],
            dark: false,
            tokens: None,
            agents: None,
        }
        .bottom(0.0, 0.0, 1024.0, 64.0)
        .unwrap();
        assert!(
            panel
                .hits
                .iter()
                .any(|hit| hit.action == Action::MediaPrevious)
        );
        assert!(panel.hits.iter().any(|hit| hit.action == Action::MediaNext));
        assert!(
            panel
                .hits
                .iter()
                .any(|hit| hit.action == Action::Model(UserAction::MediaPlayPause))
        );
        for hit in panel.hits {
            let [x, y, w, h] = hit.rect;
            assert!(x >= 0.0 && y >= 0.0 && x + w <= 1024.0 && y + h <= 64.0);
        }
    }

    #[test]
    fn media_card_opens_player_and_empty_transport_disables_only_skips() {
        for width in [640, 800, 1024] {
            for dark in [false, true] {
                for player in [None, Some(""), Some("jwm")] {
                    let mut snapshot = xbar_core::model::BarModel::default().snapshot();
                    snapshot.media.player = player.map(str::to_owned);
                    let surface =
                        cairo::ImageSurface::create(cairo::Format::ARgb32, width, 64).unwrap();
                    let ctx = Context::new(&surface).unwrap();
                    let mut panel = panel(BarEdge::Bottom, 0);
                    Painter {
                        ctx: &ctx,
                        panel: &mut panel,
                        snapshot: &snapshot,
                        tasks: &[],
                        dark,
                        tokens: None,
                        agents: None,
                    }
                    .bottom(0.0, 0.0, f64::from(width), 64.0)
                    .unwrap();
                    let open = panel
                        .hits
                        .iter()
                        .find(|hit| hit.action == Action::MediaOpen)
                        .unwrap();
                    assert!(open.contains(38.0, 32.0), "artwork opens the player");
                    assert!(open.contains(70.0, 32.0), "title opens the player");
                    for hit in panel.hits.iter().filter(|hit| {
                        matches!(
                            hit.action,
                            Action::MediaPrevious
                                | Action::MediaNext
                                | Action::Model(UserAction::MediaPlayPause)
                        )
                    }) {
                        let [x, y, w, h] = hit.rect;
                        assert!(!open.contains(x + w / 2.0, y + h / 2.0));
                        let enabled = player == Some("jwm")
                            || hit.action == Action::Model(UserAction::MediaPlayPause);
                        assert_eq!(hit.enabled, enabled);
                        assert_eq!(hit.contains(x + w / 2.0, y + h / 2.0), enabled);
                    }
                }
            }
        }
    }

    #[test]
    fn compact_dock_exposes_transport_in_stages_and_reserves_keyboard_space() {
        let mut snapshot = xbar_core::model::BarModel::default().snapshot();
        snapshot.media.player = Some("jwm".into());
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 1024, 64).unwrap();
        let ctx = Context::new(&surface).unwrap();
        for density in [0.8, 1.0, 1.25] {
            for width in [220., 225., 287., 289., 415., 417., 639., 641.] {
                let mut panel = panel(BarEdge::Bottom, 0);
                let mut tokens = ShellPalette::DARK.tokens();
                tokens.density = density;
                // Include the two 40px end caps in the physical allocation.
                let total = (width + 80.) * f64::from(density);
                Painter {
                    ctx: &ctx,
                    panel: &mut panel,
                    snapshot: &snapshot,
                    tasks: &[],
                    dark: true,
                    tokens: Some(tokens),
                    agents: None,
                }
                .draw_with_keyboard(0., 0., total, 64., false)
                .unwrap();
                let has = |action| panel.hits.iter().any(|h| h.enabled && h.action == action);
                assert!(has(Action::KeyboardMode) && has(Action::HidePanel));
                assert_eq!(
                    has(Action::Model(UserAction::MediaPlayPause)),
                    width >= 224.
                );
                assert_eq!(has(Action::MediaOpen), width >= 288.);
                assert_eq!(has(Action::MediaPrevious), width >= 416.);
                assert_eq!(has(Action::MediaNext), width >= 416.);
                let mut end = 0.;
                for hit in panel.hits {
                    let [x, y, w, h] = hit.rect;
                    assert!(x >= end && x + w <= total && y >= 0. && y + h <= 64.);
                    end = x + w;
                }
            }
        }
    }

    #[test]
    fn bottom_task_overflow_leaves_the_gap_before_search_unpainted() {
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        let tasks: Vec<_> = (0..12)
            .map(|id| crate::ipc::Task {
                id,
                incarnation: 0,
                name: format!("Task {id}"),
                class: String::new(),
                monitor: 0,
                is_focused: false,
                is_minimized: false,
                is_dock: false,
                is_desktop: false,
                is_swallowed: false,
            })
            .collect();
        for width in [640, 800, 1024, 1344] {
            for dark in [false, true] {
                let mut surface =
                    cairo::ImageSurface::create(cairo::Format::ARgb32, width, 64).unwrap();
                let ctx = Context::new(&surface).unwrap();
                let mut panel = panel(BarEdge::Bottom, 0);
                Painter {
                    ctx: &ctx,
                    panel: &mut panel,
                    snapshot: &snapshot,
                    tasks: &tasks,
                    dark,
                    tokens: None,
                    agents: None,
                }
                .bottom(0.0, 0.0, f64::from(width), 64.0)
                .unwrap();
                let overflow = panel
                    .hits
                    .iter()
                    .find(|hit| hit.action == Action::CycleTasks)
                    .unwrap();
                let search = panel
                    .hits
                    .iter()
                    .find(|hit| {
                        hit.action
                            == Action::Model(UserAction::OpenShellHub(ShellRoute::Applications))
                    })
                    .unwrap();
                // Leave room for the overflow button's soft shadow. Neither
                // control owns pixels in the remaining gap between them.
                let left = (overflow.rect[0] + overflow.rect[2] + 4.0).ceil() as usize;
                let right = search.rect[0].floor() as usize;
                assert!(right > left);
                drop(ctx);
                surface.flush();
                let stride = surface.stride() as usize;
                let data = surface.data().unwrap();
                for y in 0..64 {
                    for x in left..right {
                        let offset = y * stride + x * 4;
                        let pixel =
                            u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap());
                        assert_eq!(
                            pixel >> 24,
                            0,
                            "stray paint at ({x}, {y}), {width}px, dark={dark}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn overflow_keeps_every_task_reachable_without_overlapping_trailing_controls() {
        let snapshot = xbar_core::model::BarModel::default().snapshot();
        let tasks: Vec<_> = (0..12)
            .map(|id| crate::ipc::Task {
                id,
                incarnation: 0,
                name: format!("Task {id}"),
                class: String::new(),
                monitor: 0,
                is_focused: false,
                is_minimized: false,
                is_dock: false,
                is_desktop: false,
                is_swallowed: false,
            })
            .collect();
        for width in [
            61.0, 80.0, 120.0, 131.0, 200.0, 224.0, 280.0, 288.0, 321.0, 384.0, 416.0, 480.0,
            481.0, 640.0, 800.0, 1024.0,
        ] {
            let mut seen = std::collections::BTreeSet::new();
            let surface =
                cairo::ImageSurface::create(cairo::Format::ARgb32, width as i32, 64).unwrap();
            let ctx = Context::new(&surface).unwrap();
            for offset in 0..tasks.len() {
                let mut panel = panel(BarEdge::Bottom, offset);
                Painter {
                    ctx: &ctx,
                    panel: &mut panel,
                    snapshot: &snapshot,
                    tasks: &tasks,
                    dark: false,
                    tokens: None,
                    agents: None,
                }
                .bottom(0.0, 0.0, width, 64.0)
                .unwrap();
                assert!(
                    panel
                        .hits
                        .iter()
                        .any(|hit| hit.action == Action::CycleTasks),
                    "{width}"
                );
                for (i, hit) in panel.hits.iter().enumerate() {
                    let [x, y, w, h] = hit.rect;
                    assert!(
                        x >= 0.0 && y >= 0.0 && x + w <= width && y + h <= 64.0,
                        "{width}: {:?}",
                        hit.rect
                    );
                    if let Action::FocusWindow { id, .. } = hit.action {
                        seen.insert(id);
                    }
                    for other in &panel.hits[i + 1..] {
                        let [ox, oy, ow, oh] = other.rect;
                        assert!(
                            x + w <= ox || ox + ow <= x || y + h <= oy || oy + oh <= y,
                            "{width}: overlapping {:?} and {:?}",
                            hit.rect,
                            other.rect
                        );
                    }
                }
            }
            assert_eq!(
                seen.len(),
                tasks.len(),
                "{width}: compact task list lost reachability"
            );
        }
    }

    #[test]
    fn compact_dock_replaces_overflow_with_a_painted_launcher_and_cancels_old_presses() {
        let snapshot = xbar_core::BarModel::default().snapshot();
        let tasks = [1, 2].map(|id| crate::ipc::Task {
            id,
            incarnation: 1,
            name: format!("Task {id}"),
            class: String::new(),
            monitor: 0,
            is_focused: id == 1,
            is_minimized: false,
            is_dock: false,
            is_desktop: false,
            is_swallowed: false,
        });
        for (width, density, dark) in [(61., 0.8, false), (131., 1., true), (224., 1.25, false)] {
            let mut tokens = ShellPalette::for_dark(dark).tokens();
            tokens.density = density;
            tokens.motion_ms = 0;
            tokens.radius = 3.;
            let mut dock = panel(BarEdge::Bottom, 0);
            let draw = |dock: &mut Panel, count| {
                dock.hits.clear();
                let total = (width + 80.) * f64::from(density);
                let mut surface =
                    cairo::ImageSurface::create(cairo::Format::ARgb32, total.ceil() as i32, 64)
                        .unwrap();
                Painter {
                    ctx: &Context::new(&surface).unwrap(),
                    panel: dock,
                    snapshot: &snapshot,
                    tasks: &tasks[..count],
                    dark,
                    tokens: Some(tokens),
                    agents: None,
                }
                .draw_with_keyboard(0., 0., total, 64., false)
                .unwrap();
                dock.validate_press();
                let task = dock.hits.iter().find(|hit| hit.is_task()).unwrap();
                let action = if count == 2 {
                    Action::CycleTasks
                } else {
                    Action::Model(UserAction::OpenShellHub(ShellRoute::Applications))
                };
                let button = dock.hits.iter().find(|hit| hit.action == action).unwrap();
                let [x, y, w, h] = button.rect;
                assert!(task.rect[0] + task.rect[2] < x);
                let (cx, cy) = (x + w / 2., y + h / 2.);
                assert!(button.contains(cx, cy));
                assert_eq!(
                    dock.hits.iter().filter(|hit| hit.contains(cx, cy)).count(),
                    1
                );
                let offset = cy as usize * surface.stride() as usize + cx as usize * 4;
                let pixels = surface.data().unwrap();
                let pixel = u32::from_ne_bytes(pixels[offset..offset + 4].try_into().unwrap());
                assert_ne!(pixel >> 24, 0);
                (task.rect, button.clone())
            };
            let (task, more) = draw(&mut dock, 2);
            let previous = more.rect;
            dock.pressed = Some(more);
            let (remaining, launcher) = draw(&mut dock, 1);
            assert_eq!((task, previous), (remaining, launcher.rect));
            assert!(dock.pressed.is_none());
        }
    }

    fn compact_dock_frame(
        snapshot: &BarSnapshot,
        tasks: &[crate::ipc::Task],
        offset: usize,
    ) -> (Vec<Hit>, Vec<u8>) {
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 640, 64).unwrap();
        let mut panel = panel(BarEdge::Bottom, offset);
        let mut tokens = ShellPalette::DARK.tokens();
        tokens.accent = [1., 0.85, 0.5, 1.];
        tokens.motion_ms = 0;
        Painter {
            ctx: &Context::new(&surface).unwrap(),
            panel: &mut panel,
            snapshot,
            tasks,
            dark: true,
            tokens: Some(tokens),
            agents: None,
        }
        .bottom(0., 0., 640., 64.)
        .unwrap();
        (panel.hits, surface.data().unwrap().to_vec())
    }

    #[test]
    fn dock_shortcut_press_survives_minimized_generation_but_not_session_change() {
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.wm_sequence = Some(4);
        let mut dock = panel(BarEdge::Bottom, 0);
        let (hits, _) = compact_dock_frame(&snapshot, &[], 0);
        let hub = hits
            .into_iter()
            .find(|hit| hit.action == Action::Model(UserAction::OpenShellHub(ShellRoute::Hub)))
            .unwrap();
        dock.pressed = Some(hub.clone());
        snapshot.wm_sequence = Some(5);
        dock.invalidate_projection_press(false);
        dock.hits = compact_dock_frame(&snapshot, &[], 0).0;
        dock.validate_press();
        assert_eq!(dock.pressed.as_ref(), Some(&hub));
        dock.invalidate_projection_press(true);
        assert!(dock.pressed.is_none());
    }

    #[test]
    fn compact_tasks_reveal_titles_and_position_without_shifting_targets() {
        let snapshot = xbar_core::BarModel::default().snapshot();
        // Same class and initial on every window. A monogram alone cannot
        // distinguish the documents. Use a class with no installed icon.
        let mut tasks: Vec<_> = (0..7)
            .map(|id| crate::ipc::Task {
                id,
                incarnation: 1,
                name: "Alpha".into(),
                class: "org.jwm.DockTest".into(),
                monitor: 0,
                is_focused: false,
                is_minimized: false,
                is_dock: false,
                is_desktop: false,
                is_swallowed: false,
            })
            .collect();
        let (hits, initial) = compact_dock_frame(&snapshot, &tasks, 0);
        let task = hits
            .iter()
            .find(|h| matches!(h.action, Action::FocusWindow { id: 0, .. }))
            .unwrap();
        let more = hits
            .iter()
            .find(|h| h.action == Action::CycleTasks)
            .unwrap();
        assert!(task.rect[2] < DockTaskLayout::LABEL_MIN);
        let mut dock = panel(BarEdge::Bottom, 0);
        use xbar_core::components::DockStep;
        assert!(!dock.browse_tasks(tasks.len(), DockStep::Next));
        dock.hits = hits.clone();
        dock.pressed = Some(task.clone());
        assert!(!dock.browse_tasks(tasks.len(), DockStep::Previous));
        dock.pressed = None;
        assert!(dock.browse_tasks(tasks.len(), DockStep::Previous));
        assert_eq!(dock.task_offset, tasks.len() - 1);
        assert!(dock.browse_tasks(tasks.len(), DockStep::Next));
        assert_eq!(dock.task_offset, 0);
        assert!(dock.browse_tasks(tasks.len(), DockStep::Page));
        assert_eq!(
            dock.task_offset,
            hits.iter().filter(|hit| hit.is_task()).count()
        );
        let (wrapped, moved) = compact_dock_frame(&snapshot, &tasks, tasks.len() - 1);
        assert!(wrapped.iter().any(|h| h.same_control(more)));
        assert!(
            wrapped
                .iter()
                .any(|h| matches!(h.action, Action::FocusWindow { id: 0, .. }))
        );
        let below = ((more.rect[1] + more.rect[3]).ceil() as usize) * 640 * 4;
        assert!(initial[..below] == moved[..below]);
        assert!(
            initial[below..] != moved[below..],
            "missing overflow position"
        );

        tasks[0].name = "April".into();
        let (renamed, caption) = compact_dock_frame(&snapshot, &tasks, 0);
        assert_eq!(hits, renamed);
        assert!(initial != caption, "missing compact title");
        tasks[0].is_minimized = true;
        let (minimized, outline) = compact_dock_frame(&snapshot, &tasks, 0);
        assert!(minimized.iter().any(|h| h.rect == task.rect));
        assert!(
            caption[..below] != outline[..below],
            "missing minimized outline"
        );
    }

    #[test]
    fn dock_paint_tracks_real_focus_and_retires_displaced_targets() {
        use xbar_core::components::DockStep;
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 1024, 64).unwrap();
        let ctx = Context::new(&surface).unwrap();
        let snapshot = xbar_core::BarModel::default().snapshot();
        let mut dock = panel(BarEdge::Bottom, 0);
        let mut tasks: Vec<_> = (0..7)
            .map(|id| crate::ipc::Task {
                id,
                incarnation: id + 1,
                name: "Doc".into(),
                class: "org.jwm.DockTest".into(),
                monitor: 0,
                is_focused: id == 5,
                is_minimized: false,
                is_dock: false,
                is_desktop: false,
                is_swallowed: false,
            })
            .collect();
        let draw = |dock: &mut Panel, tasks: &[crate::ipc::Task], width| {
            dock.hits.clear();
            Painter {
                ctx: &ctx,
                panel: dock,
                snapshot: &snapshot,
                tasks,
                dark: false,
                tokens: None,
                agents: None,
            }
            .bottom(0., 0., width, 64.)
            .unwrap();
            dock.validate_press();
            dock.hits
                .iter()
                .filter_map(|hit| match hit.action {
                    Action::FocusWindow { id, .. } => Some(id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(draw(&mut dock, &tasks, 640.), [4, 5]);
        assert!(dock.browse_tasks(tasks.len(), DockStep::Page));
        dock.dock.reset();
        assert_eq!(draw(&mut dock, &tasks, 640.), [6, 0]);
        tasks[5].name.push_str(" renamed");
        assert_eq!(draw(&mut dock, &tasks, 640.), [6, 0]);
        dock.pressed = dock.hits.iter().find(|h| h.is_task()).cloned();
        dock.invalidate_projection_press(false);
        assert!(dock.pressed.is_some());
        tasks[5].incarnation += 1;
        assert_eq!(draw(&mut dock, &tasks, 640.), [4, 5]);
        assert!(dock.pressed.is_none());
        tasks[5].is_focused = false;
        tasks[2].is_focused = true;
        assert_eq!(draw(&mut dock, &tasks, 640.), [2, 3]);
        assert_eq!(draw(&mut dock, &tasks[..4], 1024.), [0, 1, 2, 3]);
        assert_eq!(dock.task_offset, 0);
    }

    #[test]
    fn playback_state_changes_the_card_and_key_but_keeps_their_hits() {
        let mut snapshot = xbar_core::BarModel::default().snapshot();
        snapshot.media.player = Some("jwm".into());
        snapshot.media.playback = xbar_core::MediaPlayback::Paused;
        let (hits, paused) = compact_dock_frame(&snapshot, &[], 0);
        snapshot.media.title = Some("  ".into());
        snapshot.media.artist = Some("".into());
        assert!(
            paused == compact_dock_frame(&snapshot, &[], 0).1,
            "empty metadata must fall back"
        );
        snapshot.media.playback = xbar_core::MediaPlayback::Playing;
        let (playing_hits, playing) = compact_dock_frame(&snapshot, &[], 0);
        assert_eq!(hits, playing_hits);
        for action in [Action::MediaOpen, Action::Model(UserAction::MediaPlayPause)] {
            let [x, y, w, h] = hits.iter().find(|hit| hit.action == action).unwrap().rect;
            assert!((y as usize..(y + h) as usize).any(|row| {
                let start = (row * 640 + x as usize) * 4;
                let end = start + w as usize * 4;
                paused[start..end] != playing[start..end]
            }));
        }
    }
}
