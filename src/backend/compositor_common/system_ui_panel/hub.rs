//! Logical control-center geometry. One index space covers headings,
//! destinations, hardware-dependent controls and the compositor hit map.

use super::{Control, ControlStyle, ListBands, Rect, contains, max_content_width, ui_theme};
use xbar_core::components::{BentoGridLayout, BentoTileSpan, BentoTileSpec, DualPaneLayout};

pub(crate) const INSET: f32 = 14.;
const GUTTER: f32 = 20.;

#[derive(Clone, Debug, PartialEq)]
pub enum Role {
    Heading,
    Route(char),
    Switch(bool),
    Slider,
    Microphone(bool),
    Media(Transport),
    Control,
    Session,
    Reading,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tile {
    pub rect: Rect,
    pub role: Role,
    pub title: String,
    pub status: String,
    pub icon: Option<char>,
}

impl Tile {
    pub(crate) fn new(role: Role, title: impl Into<String>, status: impl Into<String>) -> Self {
        Self {
            rect: [0.; 4],
            role,
            title: title.into(),
            status: status.into(),
            icon: None,
        }
    }

    pub(crate) fn position(&self, [x, y]: [f32; 2]) -> Rect {
        let [tx, ty, w, h] = self.rect;
        [x + tx, y + ty, w, h]
    }

    pub(crate) fn controls(
        &self,
        origin: [f32; 2],
        style: &ControlStyle<'_>,
    ) -> [Option<Control>; 5] {
        use ui_theme::UiPalette;
        let rect = self.position(origin);
        let [x, y, w, h] = rect;
        let ink = |alpha| UiPalette::ink(style.ui.hint_ink, alpha * style.opacity);
        let accent = |alpha| {
            let [r, g, b, _] = style.accent;
            [r, g, b, alpha * style.opacity]
        };
        if self.role == Role::Heading {
            return Default::default();
        }
        let active = self.role == Role::Switch(true);
        let route = matches!(self.role, Role::Route(_));
        let card = (!route).then(|| Control {
            rect,
            radius: super::query_radius(h),
            fill: if active {
                accent(0.14)
            } else {
                UiPalette::faded(style.ui.field, style.opacity * 0.78)
            },
            stroke: Some(if active { accent(0.46) } else { ink(0.15) }),
        });
        let badge = match self.role {
            Role::Route(_) => Some(Control {
                rect: [x + w - 36., y + (h - 22.) * 0.5, 24., 22.],
                radius: 6.,
                fill: ink(0.07),
                stroke: Some(ink(0.19)),
            }),
            Role::Media(_) => Some(Control {
                rect: self.art_frame(origin),
                radius: 10.,
                fill: accent(0.16),
                stroke: Some(accent(0.22)),
            }),
            _ => None,
        };
        let mut controls = [card, badge, None, None, None];
        if let Role::Media(transport) = &self.role {
            let start = x + transport.start(w);
            let side = (transport.button - 4.).min(h - 12.);
            controls[2] = Some(Control {
                rect: [
                    start + 1.5 * transport.button - side * 0.5,
                    y + (h - side) * 0.5,
                    side,
                    side,
                ],
                radius: side * 0.5,
                fill: accent(0.20),
                stroke: Some(accent(0.36)),
            });
            if let Some(progress) = transport.progress {
                let width = transport.time_width;
                let track = [start - width, y + h * 0.5 + 11., width, 3.];
                controls[3] = Some(Control {
                    rect: track,
                    radius: 1.5,
                    fill: ink(0.20),
                    stroke: None,
                });
                if progress > 0. {
                    controls[4] = Some(Control {
                        rect: [track[0], track[1], width * progress, track[3]],
                        radius: 1.5,
                        fill: accent(0.96),
                        stroke: None,
                    });
                }
            }
        }
        controls
    }

    pub(crate) fn art_frame(&self, origin: [f32; 2]) -> Rect {
        let [x, y, _, h] = self.position(origin);
        [x + 10., y + 8., h - 16., h - 16.]
    }
}

/// Transport controls and time readout occupy distinct horizontal spans,
/// shared by the glyphs, seeking and the existing row activation path.
#[derive(Clone, Debug, PartialEq)]
pub struct Transport {
    pub playing: bool,
    pub previous: bool,
    pub next: bool,
    pub multiple: bool,
    pub position: Option<String>,
    pub time_width: f32,
    pub progress: Option<f32>,
    pub button: f32,
}

impl Transport {
    pub(crate) fn start(&self, width: f32) -> f32 {
        width - 8. - self.button * if self.multiple { 5. } else { 3. }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct HubGrid {
    pub tiles: Vec<Tile>,
    pub size: [f32; 2],
    pub scale: f32,
    pub rail: [f32; 2],
}

impl HubGrid {
    fn available_height(height: f32, px: f32) -> f32 {
        ListBands {
            title: true,
            query: true,
            preview_actions: false,
            hint: true,
        }
        .available_height(height, px, ui_theme::palette())
        .floor()
    }

    /// A short result set needs only a single column. Keep the original
    /// tile controls, heading indices and pointer offsets even for one match.
    pub(crate) fn results(
        mut tiles: Vec<Tile>,
        viewport: [f32; 2],
        scale: f32,
        px: f32,
    ) -> Option<Self> {
        let width = (max_content_width(viewport[0]) as f32).min((px * 33.).clamp(520., 780.));
        if tiles.is_empty() || width < (px * 18.).max(340.) {
            return None;
        }
        let mut y = 0.;
        let gap = 6.;
        for tile in &mut tiles {
            let height = match &tile.role {
                Role::Heading => (px * 1.16).ceil().max(20.),
                Role::Route(_) => (px * 2.45).ceil().max(44.),
                Role::Media(t) => {
                    let h = (px * 3.9).ceil().max(64.);
                    if t.start(width) - t.time_width - h < px * 5. {
                        return None;
                    }
                    h
                }
                _ => (px + 24.).ceil().max(40.),
            };
            tile.rect = [0., y, width, height];
            y += height + gap;
        }
        let body = y - gap;
        if body > Self::available_height(viewport[1], px) {
            return None;
        }
        crate::backend::compositor_font::rgba_texture_len(
            (width * scale).ceil() as u32,
            (body * scale).ceil() as u32,
        )?;
        let start = (px * 6.3).ceil() + INSET;
        let rail = [start, width - start - (px * 4.6).ceil() - INSET];
        (rail[1] >= 80.).then_some(Self {
            tiles,
            size: [width, body],
            scale,
            rail,
        })
    }

    /// Preserve every control. If the layout cannot provide a full control
    /// and legible label for each entry, use the scrollable list instead.
    pub(crate) fn build(
        mut tiles: Vec<Tile>,
        viewport: [f32; 2],
        scale: f32,
        px: f32,
    ) -> Option<Self> {
        let ui = ui_theme::palette();
        let available = Self::available_height(viewport[1], px);
        let width = (max_content_width(viewport[0]) as f32).min((px * 53.).clamp(920., 1160.));
        if width < (px * 43.).max(720.) || !available.is_finite() || available <= 0. {
            return None;
        }
        let split = DualPaneLayout::compute([0., 0., width, available], GUTTER, 0.35);
        let [rx, _, rw, _] = split.preview?;
        let routes = tiles
            .iter()
            .take_while(|t| matches!(t.role, Role::Heading | Role::Route(_)))
            .filter(|t| matches!(t.role, Role::Route(_)))
            .count();
        if routes == 0 || routes + 1 >= tiles.len() {
            return None;
        }
        // Keep the session actions together below the destinations.
        // This reserves the wide column for media and adjustment rails.
        let session_start = tiles
            .iter()
            .position(|t| t.role == Role::Session)?
            .checked_sub(1)?;
        if session_start <= routes + 1 {
            return None;
        }
        let (main, session) = tiles.split_at_mut(session_start);
        let (left, right) = main.split_at_mut(routes + 1);
        let density = ui.semantic_tokens().density;
        let heading = (px * 1.16).ceil().max(20.);
        let action_height = (px + 17. * density).ceil().max(32.);
        let session_specs = (1..session.len())
            .map(|i| BentoTileSpec {
                span: if i == session.len() - 1 && i % 2 == 1 {
                    BentoTileSpan::Full
                } else {
                    BentoTileSpan::Half
                },
                height: action_height,
            })
            .collect::<Vec<_>>();
        let actions = BentoGridLayout::compute([0., 0.], split.list[2], 6., &session_specs);
        let session_height = heading + actions.total_height + 12.;
        let route_min = (px * 2.3).ceil().max(38.);
        let minimum = (px + 12.).ceil().max(30.);
        // First count bands, then spend spare height on gutters and larger
        // targets. Odd groups end in one wide tile, never a dangling half.
        let mut specs = Vec::with_capacity(right.len());
        let full = |t: &Tile| matches!(t.role, Role::Heading | Role::Slider | Role::Media(_));
        let mut odd = false;
        let mut rows = 0;
        let mut adjustable = 0;
        let mut fixed = 0.;
        for (i, tile) in right.iter().enumerate() {
            let end = right.get(i + 1).is_none_or(full);
            let span = if full(tile) || (!odd && end) {
                BentoTileSpan::Full
            } else {
                BentoTileSpan::Half
            };
            let height = match tile.role {
                Role::Heading => heading,
                Role::Media(_) => (px * 3.9).ceil().max(64.),
                _ => 0.,
            };
            if !odd {
                rows += 1;
                fixed += height;
                adjustable += usize::from(height == 0.);
            }
            odd = span == BentoTileSpan::Half && !odd;
            specs.push(BentoTileSpec { span, height });
        }
        let gaps = (rows - 1) as f32;
        let free = available - fixed;
        let gap = ((free - minimum * adjustable as f32) / gaps.max(1.))
            .floor()
            .clamp(4., (7. * density).round().max(4.));
        let height = ((free - gap * gaps) / adjustable.max(1) as f32)
            .floor()
            .min((px + 36. * density).round());
        if height < minimum {
            return None;
        }
        for spec in &mut specs {
            if spec.height == 0. {
                spec.height = height;
            }
        }
        let plan = BentoGridLayout::compute([rx, 0.], rw, gap, &specs);
        // A laptop can often fit every route with its status on the same
        // line. Reduce the row pitch before falling back to a scrolling list.
        let fixed_left = heading + session_height;
        let pitch_limit = ((available - fixed_left) / routes as f32).floor();
        let pitch = (route_min + 2.).min(pitch_limit);
        let body = plan.total_height.max(fixed_left + pitch * routes as f32);
        if pitch < (px + 14.).ceil().max(34.) || body > available {
            return None;
        }
        crate::backend::compositor_font::rgba_texture_len(
            (width * scale).ceil() as u32,
            (body * scale).ceil() as u32,
        )?;
        let pitch = (body - heading - session_height) / routes as f32;
        session[0].rect = [0., body - session_height + 6., split.list[2], heading];
        for action in actions.tiles {
            let mut rect = action.rect;
            rect[1] += body - actions.total_height;
            session[action.index + 1].rect = rect;
        }
        left[0].rect = [0., 0., split.list[2], heading];
        for (i, tile) in left[1..].iter_mut().enumerate() {
            tile.rect = [
                0.,
                (heading + pitch * i as f32).round(),
                split.list[2],
                (pitch - 2.).floor(),
            ];
        }
        for resolved in plan.tiles {
            let tile = &mut right[resolved.index];
            tile.rect = resolved.rect;
            if let Role::Media(transport) = &tile.role
                && transport.start(rw) - transport.time_width - tile.rect[3] < px * 5.
            {
                return None;
            }
        }
        let start = (px * 6.3).ceil() + INSET;
        let rail = [start, rw - start - (px * 4.6).ceil() - INSET];
        (rail[1] >= 80.).then_some(Self {
            tiles,
            size: [width, body],
            scale,
            rail,
        })
    }

    pub(crate) fn slider_value(&self, text_x: f32, drag: bool) -> Option<u8> {
        let [start, width] = self.rail;
        let t = (text_x + INSET - start) / width;
        (t.is_finite() && (drag || (0. ..=1.).contains(&t)))
            .then(|| (t.clamp(0., 1.) * 100.).round() as u8)
    }

    pub(crate) fn hit(&self, x: f32, y: f32) -> Option<(usize, f32)> {
        self.tiles.iter().enumerate().find_map(|(i, tile)| {
            (tile.role != Role::Heading && contains(tile.rect, x, y))
                .then_some((i, x - tile.rect[0] - INSET))
        })
    }

    pub(crate) fn media(&self) -> Option<(usize, &Tile)> {
        self.tiles
            .iter()
            .enumerate()
            .find(|(_, t)| matches!(t.role, Role::Media(_)))
    }

    /// Find the nearest tile in the requested direction. Prefer projection
    /// overlap so vertical movement stays in its column across uneven rows.
    pub(crate) fn neighbor(&self, index: usize, dx: i32, dy: i32) -> Option<usize> {
        let [x, y, w, h] = self.tiles.get(index)?.rect;
        self.tiles
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                if t.role == Role::Heading || i == index {
                    return None;
                }
                let [a, b, c, d] = t.rect;
                let (axis, side, overlap) = if dx != 0 {
                    if dx > 0 && a < x + w - 0.1 || dx < 0 && a + c > x + 0.1 {
                        return None;
                    }
                    (
                        (a + c * 0.5 - x - w * 0.5).abs(),
                        (b + d * 0.5 - y - h * 0.5).abs(),
                        b < y + h && b + d > y,
                    )
                } else {
                    if dy > 0 && b < y + h - 0.1 || dy < 0 && b + d > y + 0.1 {
                        return None;
                    }
                    (
                        (b + d * 0.5 - y - h * 0.5).abs(),
                        (a + c * 0.5 - x - w * 0.5).abs(),
                        a < x + w && a + c > x,
                    )
                };
                overlap.then_some((i, axis + side * 0.25))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }
}

impl HubGrid {
    pub(crate) fn switch(&self, origin: [f32; 2], row: usize) -> Option<super::ToggleSwitchGlass> {
        let tile = self.tiles.get(row)?;
        if !matches!(tile.role, Role::Switch(_)) {
            return None;
        }
        let [x, y, w, h] = tile.position(origin);
        Some(super::ToggleSwitchGlass {
            track: [x + w - INSET - 36., y + (h - 20.) * 0.5, 36., 20.],
            ink_cutout: [0.; 4],
        })
    }

    pub(crate) fn slider(
        &self,
        origin: [f32; 2],
        row: usize,
        level: f32,
        pressed: bool,
    ) -> Option<super::ControlGlass> {
        let tile = self.tiles.get(row)?;
        if tile.role != Role::Slider {
            return None;
        }
        let [x, y, _, h] = tile.position(origin);
        let left = x + self.rail[0];
        let width = self.rail[1];
        let cy = y + h * 0.5;
        let fill = width * level.clamp(0., 1.);
        let size = if pressed { 16. } else { 18. };
        let knob = (left + fill - size * 0.5).clamp(left, left + width - size);
        Some(super::ControlGlass {
            track: [left, cy - 6., width, 12.],
            fill: (fill > 0.).then_some([left, cy - 6., fill, 12.]),
            thumb: [knob, cy - size * 0.5, size, size],
            ink_cutout: [0.; 4],
        })
    }
}
