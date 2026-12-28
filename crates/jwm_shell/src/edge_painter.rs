use super::{Action, Hit, Panel};
use anyhow::Result;
use cairo::{Context, LinearGradient};
use xbar_core::components::{DockIndicator, DockTaskLayout, Interaction};
use xbar_core::model::{BarSnapshot, ShellRoute, UserAction};
use xbar_core::shell_palette::{Color, ShellPalette};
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
        let bx = x + (w - size) / 2.0;
        let pitch = size + Layout::GAP;
        let mut cy = y + Layout::INSET;
        for (label, action) in shortcuts.into_iter().take(layout.shortcuts) {
            self.button([bx, cy, size, size], label, action, false)?;
            cy += pitch;
        }
        if layout.agents
            && let Some(summary) = self.agents
        {
            self.button(
                [bx, cy, size, size],
                "agents",
                Action::ToggleAgents,
                self.panel.agents_expanded,
            )?;
            color(
                self.ctx,
                self.palette()
                    .button(self.panel.agents_expanded, Interaction::Rest)
                    .ink,
            );
            let label = if summary.available {
                format!("{}/{}", summary.running, summary.waiting)
            } else {
                "?".into()
            };
            text(
                self.ctx,
                &label,
                [bx, cy + size - 14.0, size, 13.0],
                9.0,
                true,
            )?;
            cy += pitch;
            if self.panel.agents_expanded {
                let action = Action::Model(UserAction::OpenShellHub(ShellRoute::AgentSessions));
                if summary.picker_available {
                    self.button([bx, cy, size, 28.0], "↗", action, false)?;
                } else {
                    self.flat_button_enabled([bx, cy, size, 28.0], "", action, false)?;
                    color(self.ctx, self.palette().muted_ink);
                    text(self.ctx, "Picker", [x, cy, w, 13.0], 9.0, true)?;
                    text(self.ctx, "unavailable", [x, cy + 13.0, w, 13.0], 8.0, true)?;
                }
                cy += 28.0 + Layout::GAP;
            }
        }
        let view = |tag| {
            Action::Model(UserAction::ViewTagOn {
                tag,
                monitor: self.snapshot.monitor,
            })
        };
        if !layout.workspaces.is_empty() {
            self.rule(bx + size * 0.15, cy + 3.0, size * 0.7)?;
            cy += Layout::SECTION;
        }
        for tag in &tags[layout.workspaces.clone()] {
            let state = tag.state;
            let rect = [bx, cy, size, size];
            self.button(rect, &tag.number.to_string(), view(tag.id), state.selected)?;
            // Keep the mark under the number, clear of two-digit workspace labels.
            if state.urgent || state.occupied || state.filled {
                let ink = self.palette().button(state.selected, Interaction::Rest).ink;
                let mx = bx + size / 2.0;
                let my = cy + size - 6.0;
                self.ctx.new_path();
                if state.urgent {
                    let warning = self
                        .tokens
                        .unwrap_or_else(|| self.palette().tokens())
                        .warning;
                    color(self.ctx, warning);
                    self.ctx.move_to(mx, my - 3.0);
                    self.ctx.line_to(mx + 3.0, my);
                    self.ctx.line_to(mx, my + 3.0);
                    self.ctx.line_to(mx - 3.0, my);
                    self.ctx.close_path();
                    self.ctx.fill_preserve()?;
                    color(self.ctx, ink);
                    self.ctx.set_line_width(1.0);
                    self.ctx.stroke()?;
                } else {
                    color(self.ctx, ink);
                    self.ctx.arc(mx, my, 1.8, 0.0, std::f64::consts::TAU);
                    self.ctx.fill()?;
                }
            }
            cy += pitch;
        }
        let fy = y + h - size - Layout::INSET;
        let pages = tags.len().div_ceil(layout.page_size);
        if (2..=6).contains(&pages) && !layout.workspaces.is_empty() {
            let page = nav.index / layout.page_size;
            for i in 0..pages {
                let center = bx + size / 2.0 + (i as f64 - (pages - 1) as f64 / 2.0) * 7.0;
                let width = if i == page { 6.0 } else { 3.0 };
                rounded(self.ctx, center - width / 2.0, fy - 10.5, width, 3.0, 1.5);
                color(
                    self.ctx,
                    if i == page {
                        self.palette().accent
                    } else {
                        self.palette().divider
                    },
                );
                self.ctx.fill()?;
            }
        } else if layout.shortcuts > 0 {
            self.rule(bx + size * 0.15, fy - 9.0, size * 0.7)?;
        }
        let rect = [bx, fy, size, size];
        if let Some(next) = layout.next {
            let tag = tags[next];
            self.button(rect, &format!("→{}", tag.number), view(tag.id), false)?;
        } else {
            self.button(
                rect,
                "+",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Applications)),
                false,
            )?;
        }
        Ok(())
    }

    pub(crate) fn right(&mut self, x: f64, y: f64, w: f64, h: f64) -> Result<()> {
        let size = (w - 12.0).clamp(1.0, 44.0);
        let bx = x + (w - size) / 2.0;
        let footer = y + h - size - 8.0;
        let mut cy = y + 8.0;
        const LEVEL_MIN: f64 = 88.0;
        const LEVEL_GAP: f64 = 10.0;
        const PAIR_MIN: f64 = 2.0 * LEVEL_MIN + LEVEL_GAP;
        const NOTICE: f64 = 50.0;
        let room = footer - cy - 14.0;
        // A short rail can still accommodate both sliders by dropping
        // the notification shortcut before sacrificing a whole level.
        if room >= NOTICE && !(PAIR_MIN..PAIR_MIN + NOTICE).contains(&room) {
            self.flat_button(
                [bx, cy, size, 36.0],
                "♧",
                Action::Model(UserAction::OpenShellHub(ShellRoute::Notifications)),
            )?;
            if self.agents.is_some_and(|agents| agents.waiting > 0) {
                color(self.ctx, self.palette().accent);
                self.ctx
                    .arc(bx + size - 7.0, cy + 7.0, 3.5, 0.0, std::f64::consts::TAU);
                self.ctx.fill()?;
            }
            cy += NOTICE;
        }

        // Budget both levels before shortcuts. A small change in height must
        // never grow the first slider at the expense of the second one.
        let shortcuts = [
            ("activity", ShellRoute::LiveActivities),
            ("◐", ShellRoute::Theme),
            ("▤", ShellRoute::Calendar),
            ("▣", ShellRoute::Wallpaper),
        ];
        let available = (footer - cy - 14.0).max(0.0);
        let quick = size.min(40.0);
        let stride = quick + 8.0;
        let levels = if available >= PAIR_MIN {
            2
        } else {
            usize::from(available >= LEVEL_MIN)
        };
        let count =
            (((available - PAIR_MIN - 12.0).max(0.0) / stride) as usize).min(shortcuts.len());
        let group = if count > 0 {
            count as f64 * stride + 12.0
        } else {
            0.0
        };
        let sh = ((available - group + LEVEL_GAP) / levels.max(1) as f64 - LEVEL_GAP).min(180.0);
        for (audio, label, value) in [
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
        ]
        .into_iter()
        .take(levels)
        {
            let palette = self.palette();
            let hovered = self.panel.hovered.is_some_and(|index| {
                index == self.panel.hits.len() || index == self.panel.hits.len() + 1
            });
            let icon = [bx, cy, size, 32.0];
            let action = Action::Model(if audio && value.is_some() {
                UserAction::ToggleMute
            } else {
                UserAction::OpenShellHub(ShellRoute::Hub)
            });
            let pressed =
                self.pressed(icon, &action)
                    || self.panel.pressed.as_ref().is_some_and(|hit| {
                        hit.slider.is_some_and(|(is_audio, ..)| is_audio == audio)
                    });
            self.control_surface([bx, cy, size, sh], false, hovered, pressed)?;
            self.ink();
            symbol(self.ctx, label, icon)?;
            self.panel.hits.push(Hit {
                rect: icon,
                action,
                slider: None,
                enabled: true,
                slider_value: None,
            });

            let top = cy + 35.0;
            let length = sh - 58.0;
            let center = bx + size / 2.0;
            let muted = audio && self.snapshot.audio.muted;
            rounded(self.ctx, center - 6.0, top, 12.0, length, 6.0);
            color(self.ctx, palette.track);
            self.ctx.fill()?;
            if let Some(value) = value {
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
                self.ctx
                    .arc(center, top + length - fill, 4.0, 0.0, std::f64::consts::TAU);
                color(self.ctx, palette.button(true, Interaction::Rest).ink);
                self.ctx.fill_preserve()?;
                color(self.ctx, accent);
                self.ctx.set_line_width(1.4);
                self.ctx.stroke()?;
            }
            let reading = value.map_or_else(|| "—".to_owned(), |n| format!("{}%", n.rounded()));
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
                [bx, cy + sh - 19.0, size, 17.0],
                10.5,
                true,
            )?;
            self.panel.hits.push(Hit {
                rect: [bx, top, size, length],
                action: Action::Model(if audio {
                    UserAction::ToggleMute
                } else {
                    UserAction::OpenShellHub(ShellRoute::Hub)
                }),
                slider: Some((audio, top, length)),
                enabled: value.is_some(),
                slider_value: value,
            });
            cy += sh + LEVEL_GAP;
        }
        if count > 0 {
            self.rule(bx + size * 0.15, cy, size * 0.7)?;
            cy += 10.0;
        }
        for (label, route) in shortcuts.into_iter().take(count) {
            self.button(
                [x + (w - quick) / 2.0, cy, quick, quick],
                label,
                Action::Model(UserAction::OpenShellHub(route)),
                false,
            )?;
            cy += stride;
        }
        self.flat_button(
            [bx, footer, size, size],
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
        if media_width >= 96.0 {
            let art = 36.0_f64.min(size);
            let ax = x + 20.0;
            let ay = y + (h - art) / 2.0;
            self.flat_button(
                [ax - 6.0, cy, controls_x - ax + 2.0, size],
                "",
                Action::MediaOpen,
            )?;
            // Harmonize the music tile with the live desktop/wallpaper accent
            // while keeping dark lower depth so the white note glyph pops.
            let accent = self.palette().accent;
            rounded(self.ctx, ax, ay, art, art, 9.0);
            let gradient = LinearGradient::new(ax, ay, ax + art, ay + art);
            gradient.add_color_stop_rgb(
                0.0,
                f64::from((accent[0] * 0.85 + 0.12).min(1.0)),
                f64::from((accent[1] * 0.85 + 0.12).min(1.0)),
                f64::from((accent[2] * 0.85 + 0.12).min(1.0)),
            );
            gradient.add_color_stop_rgb(
                1.0,
                f64::from(accent[0] * 0.28),
                f64::from(accent[1] * 0.28),
                f64::from(accent[2] * 0.28),
            );
            self.ctx.set_source(&gradient)?;
            self.ctx.fill()?;
            self.ctx.set_source_rgba(0.96, 0.98, 1.0, 0.96);
            symbol(self.ctx, "♫", [ax + 4.0, ay + 4.0, art - 8.0, art - 8.0])?;
            if media.playback == xbar_core::model::MediaPlayback::Playing && art >= 24.0 {
                // Subtle 3-bar playing equalizer cue inside the artwork corner.
                for (i, bh) in [(0, 4.5_f64), (1, 7.5), (2, 5.5)] {
                    let bar_x = ax + art - 10.5 + f64::from(i) * 2.8;
                    let bar_y = ay + art - 3.5 - bh;
                    rounded(self.ctx, bar_x, bar_y, 1.8, bh, 0.9);
                    self.ctx.fill()?;
                }
            }
            if media_width >= 218.0 {
                let tx = ax + art + 12.0;
                let tw = controls_x - tx - 10.0;
                let two_lines = size >= 36.0;
                self.ink();
                text(
                    self.ctx,
                    media.title.as_deref().unwrap_or("Open player"),
                    [tx, cy, tw, if two_lines { size * 0.5 } else { size }],
                    11.5,
                    false,
                )?;
                if two_lines {
                    color(self.ctx, self.palette().muted_ink);
                    text(
                        self.ctx,
                        media
                            .artist
                            .as_deref()
                            .or(media.player.as_deref())
                            .unwrap_or("JWM Media"),
                        [tx, cy + size * 0.5, tw, size * 0.5],
                        10.0,
                        false,
                    )?;
                }
            }
        }
        if media_width > 0.0 {
            let has_player = media
                .player
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty());
            let transport = |index: f64| [controls_x + index * 34.0, cy, 30.0, size];
            if skips {
                self.flat_button_enabled(
                    transport(0.0),
                    "previous",
                    Action::MediaPrevious,
                    has_player,
                )?;
            }
            self.flat_button(
                transport(if skips { 1.0 } else { 0.0 }),
                if media.playback == xbar_core::model::MediaPlayback::Playing {
                    "Ⅱ"
                } else {
                    "▶"
                },
                Action::Model(UserAction::MediaPlayPause),
            )?;
            if skips {
                self.flat_button_enabled(transport(2.0), "next", Action::MediaNext, has_player)?;
            }
            color(self.ctx, self.palette().divider);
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
        for task in self
            .tasks
            .iter()
            .cycle()
            .skip(self.panel.task_offset % self.tasks.len().max(1))
            .take(layout.visible)
        {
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
        self.button(rect, "", action, task.is_focused)?;
        let compact = w < DockTaskLayout::LABEL_MIN;
        let base_icon = 24.0_f64.min((h - 8.0).max(1.0)).min((w - 8.0).max(1.0));
        let max_icon = (h - 3.0).max(base_icon).min((w - 4.0).max(base_icon));
        let icon_size = (base_icon * f64::from(icon_scale)).min(max_icon);
        let lift =
            f64::from(xbar_core::components::DockMagnification::DEFAULT.lift_px(icon_scale, 3.0));
        let ix = x + if compact {
            (w - icon_size) / 2.0
        } else {
            (10.0 - (icon_size - base_icon) * 0.35).max(4.0)
        };
        let iy = (y + (h - icon_size) / 2.0 - lift).max(y + 1.0);
        app_icon(
            self.ctx,
            &task.class,
            &task.name,
            [ix, iy, icon_size, icon_size],
            task.is_focused,
        )?;
        color(
            self.ctx,
            self.palette()
                .button(task.is_focused, Interaction::Rest)
                .ink,
        );
        if !compact {
            text(
                self.ctx,
                &task.name,
                [x + base_icon + 20.0, y, w - base_icon - 32.0, h],
                11.0,
                false,
            )?;
        }
        let mark = DockIndicator::for_task(task.is_focused, task.is_minimized);
        let [mx, my, mw, mh] = mark.bounds(rect.map(|v| v as f32)).map(f64::from);
        let palette = self.palette();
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

fn app_icon(ctx: &Context, class: &str, title: &str, rect: [f64; 4], selected: bool) -> Result<()> {
    let [x, y, w, h] = rect;
    rounded(ctx, x, y, w, h, 7.0);
    ctx.set_source_rgba(1.0, 1.0, 1.0, if selected { 0.88 } else { 0.72 });
    ctx.fill()?;
    ctx.set_source_rgb(0.08, 0.39, 0.80);
    let initial = class
        .chars()
        .chain(title.chars())
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "□".into());
    text(ctx, &initial, rect, 13.0, true)?;
    if class.is_empty() {
        return Ok(());
    }
    use xbar_core::presentation::{ImageSource, NodeId, Rect, Scene, SceneNode, Size, VisualState};
    thread_local! {
        static ICONS: std::cell::RefCell<(xbar_core::app_icon::AppIconResolver,xbar_core::render::cairo::CairoRenderer)> = std::cell::RefCell::new((
            xbar_core::app_icon::AppIconResolver::new(24),
            xbar_core::render::cairo::CairoRenderer::new(pango::FontDescription::from_string("Sans 11"))));
    }
    ICONS.with(|cache| -> Result<()> {
        let mut cache = cache.borrow_mut();
        let icon = cache.0.resolve(class).cloned();
        if let Some(icon) = icon {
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
            ctx.save()?;
            rounded(ctx, x, y, w, h, 7.0);
            ctx.clip();
            let result = cache.1.render(ctx, &scene);
            ctx.restore()?;
            result?;
        }
        Ok(())
    })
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
                    let mut bottom = 0.;
                    for hit in &panel.hits {
                        let [x, y, w, h] = hit.rect;
                        assert!(w > 0. && h > 0. && x >= 12. && x + w <= 78.001);
                        assert!(
                            y >= bottom && y + h <= height + 0.001,
                            "{edge:?} {height} {density} {hit:?}"
                        );
                        bottom = y + h;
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
                    } else {
                        let sliders: Vec<_> = panel
                            .hits
                            .iter()
                            .filter(|hit| hit.slider.is_some())
                            .collect();
                        assert_eq!(sliders.len(), 2);
                        assert_eq!(sliders[0].rect[3], sliders[1].rect[3]);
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
                        panel.pressed = Some(sliders[0].clone());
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
                .left(12.0, 0.0, 60.0, 680.0)
                .unwrap();
                let rows: Vec<_> = panel
                    .hits
                    .iter()
                    .take(panel.hits.len() - 1)
                    .filter_map(|hit| match &hit.action {
                        Action::Model(UserAction::ViewTagOn { tag, .. }) => Some(tag.index()),
                        _ => None,
                    })
                    .collect();
                assert!(rows.len() <= 4);
                seen.extend(rows);
                if let Action::Model(UserAction::ViewTagOn { tag, .. }) =
                    panel.hits.last().unwrap().action
                {
                    snapshot.active_tag = Some(tag);
                } else {
                    break;
                }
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
}
