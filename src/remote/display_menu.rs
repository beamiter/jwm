//! The display chooser is local to the viewer. Both backends use the
//! same hit boxes, pressed state, keyboard actions and menu rendering.
use super::{
    canvas::{Canvas, PaintScale},
    source_session::SourceId,
    source_wire::{SourceCatalog, SourceEntry},
};
use crate::config::Config;
use std::time::{Duration, Instant};
use xbar_core::components::Interaction;
use xbar_core::shell_palette::ShellPalette;
use xkbcommon::xkb::keysyms;

const HEADER: usize = 38;
const ROW: usize = 38;
const FOOTER: usize = 34;
const WIDTH: usize = 360;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Header,
    Row(usize),
    Panel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    // The parent may use output pixels as its surface coordinates. Keep
    // sizing, positioning, hit testing and the canvas on a single grid.
    scale: PaintScale,
    left: usize,
    width: usize,
    rows: usize,
}

impl Layout {
    fn new((w, h): (u16, u16), count: usize, preferred: PaintScale) -> Option<Self> {
        let scale = preferred
            .fit(w.into(), 180)
            .fit(h.into(), HEADER + FOOTER + ROW);
        let width = WIDTH.min(scale.logical(w.into()));
        let rows = scale.logical(h.into()).saturating_sub(HEADER + FOOTER) / ROW;
        (count > 0 && width >= 180 && rows > 0).then(|| Self {
            scale,
            left: usize::from(w).saturating_sub(scale.pixel(width)) / 2,
            width,
            rows: rows.min(count),
        })
    }

    fn height(self, open: bool) -> usize {
        if open {
            HEADER + ROW * self.rows + FOOTER
        } else {
            HEADER
        }
    }

    fn hit(self, x: i16, y: i16, open: bool, offset: usize) -> Option<Hit> {
        let y = self.scale.logical(usize::try_from(y).ok()?);
        if !(self.left..self.left + self.scale.pixel(self.width))
            .contains(&usize::try_from(x).ok()?)
            || y >= self.height(open)
        {
            return None;
        }
        Some(if y < HEADER {
            Hit::Header
        } else if y < HEADER + self.rows * ROW {
            Hit::Row(offset + (y - HEADER) / ROW)
        } else {
            Hit::Panel
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Pass,
    Consume,
    Release,
    Select(SourceId),
    Cycle,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Input {
    Motion(i16, i16),
    Leave,
    Press(u8, i16, i16),
    Release(u8, i16, i16),
    Key(u32, bool),
    Next,
}

/// Only a release of this physical key stops its current navigation action.
#[cfg(feature = "remote-wayland")]
pub(super) struct HeldArrow {
    pub(super) code: u8,
    pub(super) symbol: u32,
    pub(super) next: Instant,
    pub(super) interval: Duration,
}

pub(super) struct DisplayMenu {
    entries: Vec<SourceEntry>,
    current: usize,
    scale: PaintScale,
    layout: Option<Layout>,
    visible: bool,
    open: bool,
    focus: usize,
    offset: usize,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    dirty: bool,
    pub(super) hide_at: Option<Instant>,
    // Client-side repeats belong to one opening of the chooser. A hide,
    // resize or catalog replacement must not carry one into the next.
    #[cfg(feature = "remote-wayland")]
    pub(super) held_arrow: Option<HeldArrow>,
    palette: ShellPalette,
    font: String,
}

impl DisplayMenu {
    pub(super) fn new(catalog: &SourceCatalog, size: (u16, u16)) -> Self {
        let config = Config::load_from_file(Config::resolve_load_path()).unwrap_or_default();
        Self {
            entries: catalog.entries.clone(),
            current: 0,
            scale: PaintScale::ONE,
            layout: Layout::new(size, catalog.entries.len(), PaintScale::ONE),
            visible: false,
            open: false,
            focus: 0,
            offset: 0,
            hover: None,
            pressed: None,
            dirty: true,
            hide_at: None,
            #[cfg(feature = "remote-wayland")]
            held_arrow: None,
            palette: ShellPalette::for_dark(!matches!(config.ui_theme(), "glass" | "paper")),
            font: config.system_ui_font().to_owned(),
        }
    }
    pub(super) fn resize(&mut self, size: (u16, u16)) {
        let next = Layout::new(size, self.entries.len(), self.scale);
        if next != self.layout {
            self.hide();
            self.layout = next;
        }
    }
    #[cfg(any(feature = "remote-wayland", test))]
    pub(super) fn set_scale(&mut self, size: (u16, u16), scale: PaintScale) {
        self.scale = scale;
        self.resize(size);
    }
    pub(super) fn update(&mut self, catalog: &SourceCatalog, size: (u16, u16)) {
        self.hide();
        self.entries.clone_from(&catalog.entries);
        self.offset = 0;
        self.resize(size);
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.id == catalog.current.source)
        {
            self.current = index;
            if self.entries.len() > 1 {
                self.show(index);
            }
        }
    }
    pub(super) fn is_open(&self) -> bool {
        self.open
    }
    #[cfg(feature = "remote-wayland")]
    pub(super) fn owns_pointer(&self) -> bool {
        self.open || self.hover.is_some() || self.pressed.is_some()
    }
    // A catalog update can show the chooser over a stationary pointer.
    // Query the visible hit boxes without restarting its hide timer.
    #[cfg(feature = "remote-wayland")]
    pub(super) fn covers(&self, x: i16, y: i16) -> bool {
        self.visible
            && self.entries.len() > 1
            && self
                .layout
                .is_some_and(|layout| layout.hit(x, y, self.open, self.offset).is_some())
    }
    pub(super) fn repaint(&mut self) {
        self.dirty = true;
    }
    pub(super) fn needs_paint(&self) -> bool {
        self.dirty || self.hide_at.is_some_and(|at| Instant::now() >= at)
    }
    fn show(&mut self, current: usize) {
        self.hide();
        self.visible = true;
        self.current = current;
        self.focus = current;
        self.hide_at = Some(Instant::now() + Duration::from_secs(4));
    }

    pub(super) fn cancel_repeat(&mut self) {
        #[cfg(feature = "remote-wayland")]
        {
            self.held_arrow = None;
        }
    }

    pub(super) fn hide(&mut self) {
        self.visible = false;
        self.open = false;
        self.cancel_repeat();
        self.pressed = None;
        self.hover = None;
        self.hide_at = None;
        self.dirty = true;
    }

    pub(super) fn dismiss_notice(&mut self) -> bool {
        if self.entries.len() != 1 || !self.visible || self.layout.is_none() {
            return false;
        }
        self.hide();
        true
    }

    fn focus(&mut self, index: usize, layout: Layout) {
        self.focus = index;
        self.offset = self
            .offset
            .clamp((index + 1).saturating_sub(layout.rows), index)
            .min(self.entries.len() - layout.rows);
        self.dirty = true;
    }

    fn select(&mut self, index: usize) -> Action {
        self.hide();
        if self.current == index {
            Action::Consume
        } else {
            Action::Select(self.entries[index].id)
        }
    }

    pub(super) fn event(&mut self, event: Input, dragging: bool) -> Action {
        if self.entries.is_empty() {
            return Action::Pass;
        }
        if matches!(event, Input::Next) {
            if self.entries.len() == 1 {
                self.show(0);
                return Action::Release;
            }
            self.hide();
            return Action::Cycle;
        }
        let Some(layout) = self.layout else {
            return Action::Pass;
        };
        if self.entries.len() == 1 {
            if matches!(event, Input::Press(..)) && self.dismiss_notice() {
                return Action::Consume;
            }
            return Action::Pass;
        }
        match event {
            Input::Motion(x, y) if !dragging => {
                let hit = layout.hit(x, y, self.open, self.offset);
                if !self.visible && hit == Some(Hit::Header) && y < layout.scale.pixel(6) as i16 {
                    self.visible = true;
                    self.dirty = true;
                }
                if !self.visible {
                    return Action::Pass;
                }
                if hit != self.hover {
                    self.hover = hit;
                    self.dirty = true;
                    if let Some(Hit::Row(index)) = hit {
                        self.focus(index, layout);
                    }
                }
                if hit.is_some() || self.open || self.pressed.is_some() {
                    self.hide_at = None;
                    return Action::Consume;
                }
                self.hide();
            }
            Input::Leave if !self.open => {
                self.hide();
            }
            Input::Press(detail, x, y) if self.visible && !dragging => {
                self.cancel_repeat();
                let hit = layout.hit(x, y, self.open, self.offset);
                if hit.is_none() {
                    let was_open = self.open;
                    self.hide();
                    return if was_open {
                        Action::Consume
                    } else {
                        Action::Pass
                    };
                }
                self.dirty = true;
                self.hide_at = None;
                if self.open && matches!(detail, 4 | 5) {
                    self.offset = if detail == 4 {
                        self.offset.saturating_sub(1)
                    } else {
                        (self.offset + 1).min(self.entries.len() - layout.rows)
                    };
                    self.hover = layout.hit(x, y, true, self.offset);
                    self.focus = self.focus.clamp(self.offset, self.offset + layout.rows - 1);
                    self.pressed = None;
                } else if detail == 1 {
                    self.pressed = hit;
                    return Action::Release;
                }
                return Action::Consume;
            }
            Input::Release(detail, x, y) if self.pressed.is_some() || self.open => {
                if detail == 1 {
                    self.dirty = true;
                    let hit = layout.hit(x, y, self.open, self.offset);
                    if self.pressed.take() == hit {
                        match hit {
                            Some(Hit::Header) if !self.open => {
                                self.open = true;
                                self.focus(self.current, layout);
                            }
                            Some(Hit::Header) => self.hide(),
                            Some(Hit::Row(index)) => return self.select(index),
                            _ => {}
                        }
                    } else if !self.open {
                        self.hide();
                    }
                }
                return Action::Consume;
            }
            Input::Key(symbol, true) if self.open => {
                self.pressed = None;
                self.hover = None;
                let n = self.entries.len();
                match symbol {
                    keysyms::KEY_Down => self.focus((self.focus + 1) % n, layout),
                    keysyms::KEY_Up => self.focus((self.focus + n - 1) % n, layout),
                    keysyms::KEY_Home => self.focus(0, layout),
                    keysyms::KEY_End => self.focus(n - 1, layout),
                    keysyms::KEY_Escape => self.hide(),
                    keysyms::KEY_Return | keysyms::KEY_KP_Enter => return self.select(self.focus),
                    _ => {}
                }
                return Action::Consume;
            }
            Input::Key(_, false) if self.open => return Action::Consume,
            _ => {}
        }
        Action::Pass
    }

    pub(super) fn paint(&mut self, density: Option<PaintScale>) -> Option<(i32, Canvas<'_>)> {
        if self.hide_at.is_some_and(|at| Instant::now() >= at) {
            self.hide();
        }
        self.dirty = false;
        let layout = self.layout.filter(|_| self.visible)?;
        let w = layout.width;
        let single = self.entries.len() == 1;
        let h = if single { 68 } else { layout.height(self.open) };
        let p = self.palette;
        let mut c = Canvas::scaled(w, h, p.panel, &self.font, density.unwrap_or(layout.scale));
        if single {
            c.text(12, 10, "One view shared", 15., p.ink, w - 24);
            c.text(
                12,
                36,
                if w >= 300 {
                    "On the host, open Remote Control → Shared displays"
                } else {
                    "Check host sharing"
                },
                13.,
                p.muted_ink,
                w - 24,
            );
        } else {
            self.draw_choices(&mut c, layout);
        }
        c.rect(0, 0, w, 3, p.accent);

        Some((layout.left as i32, c))
    }
    fn draw_choices(&self, c: &mut Canvas<'_>, layout: Layout) {
        let w = layout.width;
        let h = layout.height(self.open);
        let p = self.palette;
        let active = self.hover == Some(Hit::Header);
        let header = p.button(
            false,
            Interaction::resolve(true, active, self.pressed == Some(Hit::Header)),
        );
        c.rect(0, 0, w, HEADER, Canvas::wash(p.field, header.wash));

        c.text(
            12,
            10,
            &format!("Displays   {}/{}", self.current + 1, self.entries.len()),
            14.,
            p.ink,
            118,
        );
        if w > 230 {
            c.text(
                132,
                10,
                &self.entries[self.current].label,
                14.,
                p.muted_ink,
                w - 168,
            );
        }
        c.text(w - 26, 9, if self.open { "▴" } else { "▾" }, 16., p.ink, 20);
        if self.open {
            for i in self.offset..self.offset + layout.rows {
                let y = HEADER + (i - self.offset) * ROW;
                let hit = Some(Hit::Row(i));
                let style = p.button(
                    i == self.focus,
                    Interaction::resolve(true, self.hover == hit, self.pressed == hit),
                );
                if i == self.focus || style.wash.is_some() {
                    c.rect(
                        6,
                        y + 2,
                        w - 12,
                        ROW - 4,
                        Canvas::wash(
                            if i == self.focus { style.top } else { p.panel },
                            style.wash,
                        ),
                    );
                }
                if i == self.current {
                    c.text(15, y + 9, "✓", 15., style.ink, 20);
                }
                c.text(40, y + 9, &self.entries[i].label, 15., style.ink, w - 54);
            }
            c.rect(
                8,
                h - FOOTER,
                w - 16,
                1,
                Canvas::wash(p.panel, Some(p.divider)),
            );
            c.text(
                13,
                h - FOOTER + 8,
                "Super+Shift+R   Next display",
                13.,
                p.muted_ink,
                w - 26,
            );
            if w >= 300 {
                c.text(
                    w - 93,
                    h - FOOTER + 8,
                    &format!("{} / {}", self.focus + 1, self.entries.len()),
                    13.,
                    p.muted_ink,
                    80,
                );
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn native_interaction_wash_preserves_light_and_dark_surface_contrast() {
        for p in [ShellPalette::DARK, ShellPalette::LIGHT] {
            for state in [Interaction::Hover, Interaction::Press] {
                let button = p.button(false, state);
                let color = Canvas::wash(p.field, button.wash);
                assert!((color[1] - button.ink[1]).abs() > 0.45);
            }
        }
    }

    #[test]
    fn layout_keeps_scrolled_rows_and_header_inside_their_hit_boxes() {
        let layout = Layout::new((640, 165), 32, PaintScale::ONE).unwrap();
        assert_eq!(layout.rows, 2);
        let x = layout.left as i16;
        assert_eq!(layout.hit(x - 1, 0, true, 30), None);
        assert_eq!(layout.hit(x, 0, true, 30), Some(Hit::Header));
        assert_eq!(layout.hit(x, 38, false, 30), None);
        assert_eq!(layout.hit(x, 38, true, 30), Some(Hit::Row(30)));
        assert_eq!(layout.hit(x, 113, true, 30), Some(Hit::Row(31)));
        assert_eq!(layout.hit(x, 114, true, 30), Some(Hit::Panel));
        assert_eq!(layout.hit(x, 148, true, 30), None);
        assert!(Layout::new((160, 120), 2, PaintScale::ONE).is_none());
        assert!(Layout::new((180, 100), 2, PaintScale::ONE).is_none());
    }

    pub(in crate::remote) fn catalog() -> SourceCatalog {
        SourceCatalog {
            current: crate::remote::source_session::SourceVersion {
                epoch: 1,
                source: SourceId(11),
            },
            entries: [11, 29, 57]
                .into_iter()
                .map(|id| SourceEntry {
                    id: SourceId(id),
                    label: format!("Output {id}"),
                })
                .collect(),
        }
    }
    fn chooser() -> DisplayMenu {
        let catalog = catalog();
        let mut menu = DisplayMenu::new(&catalog, (640, 480));
        menu.update(&catalog, (640, 480));
        menu
    }
    fn open(menu: &mut DisplayMenu) {
        let layout = menu.layout.unwrap();
        let x = (layout.left + layout.scale.pixel(layout.width) / 2) as i16;
        assert_eq!(menu.event(Input::Motion(x, 2), false), Action::Consume);
        assert_eq!(menu.event(Input::Press(1, x, 12), false), Action::Release);
        assert_eq!(menu.event(Input::Release(1, x, 12), false), Action::Consume);
        assert!(menu.is_open());
    }

    #[test]
    fn chooser_scale_uses_painted_row_edges_for_pointer_selection() {
        for (preferred, dimensions, second_row) in [
            (120, (360, 186), 76),
            (150, (450, 233), 95),
            (160, (480, 248), 101),
            (240, (720, 372), 152),
        ] {
            let mut menu = chooser();
            menu.set_scale((1008, 752), PaintScale::from_120ths(preferred));
            open(&mut menu);
            let layout = menu.layout.unwrap();
            let x = layout.left as i16;
            let edge = x + dimensions.0 as i16;
            assert_eq!(layout.hit(x - 1, second_row, true, 0), None);
            assert_eq!(layout.hit(edge, second_row, true, 0), None);
            assert_eq!(layout.hit(x, second_row - 1, true, 0), Some(Hit::Row(0)));
            assert_eq!(layout.hit(edge - 1, second_row, true, 0), Some(Hit::Row(1)));
            {
                let (left, canvas) = menu.paint(None).unwrap();
                assert_eq!(left as usize * 2 + dimensions.0, 1008);
                assert_eq!(canvas.pixel_size(), dimensions);
            }
            assert_eq!(
                menu.event(Input::Press(1, 510, second_row), false),
                Action::Release
            );
            assert_eq!(
                menu.event(Input::Release(1, 510, second_row), false),
                Action::Select(SourceId(29))
            );
        }
    }

    #[test]
    fn chooser_fits_small_windows_and_drops_a_press_on_scale_change() {
        let mut menu = chooser();
        open(&mut menu);
        assert_eq!(menu.event(Input::Press(1, 320, 90), false), Action::Release);
        menu.set_scale((640, 480), PaintScale::from_120ths(240));
        assert!(!menu.is_open());
        assert_eq!(menu.event(Input::Release(1, 320, 90), false), Action::Pass);
        menu.set_scale((320, 190), PaintScale::from_120ths(480));
        let layout = menu.layout.unwrap();
        assert!(layout.width >= 180 && layout.rows == 1);
        assert!(layout.scale.pixel(layout.width) <= 320);
        assert!(layout.scale.pixel(layout.height(true)) <= 190);
        menu.resize((1440, 900));
        assert_eq!(menu.layout.unwrap().scale, PaintScale::from_120ths(480));
    }

    #[test]
    fn a_denser_buffer_alone_preserves_logical_menu_geometry() {
        let mut menu = chooser();
        open(&mut menu);
        let layout = menu.layout.unwrap();
        let (left, canvas) = menu.paint(Some(PaintScale::from_120ths(240))).unwrap();
        assert_eq!((left, canvas.width, canvas.height), (140, 360, 186));
        assert_eq!(canvas.pixel_size(), (720, 372));
        assert_eq!(layout.hit(320, 76, true, 0), Some(Hit::Row(1)));
    }

    #[test]
    fn shared_display_picker_selects_an_authorized_id_locally() {
        let mut menu = chooser();
        open(&mut menu);
        assert_eq!(
            menu.event(Input::Key(keysyms::KEY_End, true), false),
            Action::Consume
        );
        assert_eq!(
            menu.event(Input::Key(keysyms::KEY_Return, true), false),
            Action::Select(SourceId(57))
        );
        assert!(!menu.is_open());
        open(&mut menu);
        assert_eq!(menu.event(Input::Press(1, 320, 90), false), Action::Release);
        assert_eq!(
            menu.event(Input::Release(1, 320, 90), false),
            Action::Select(SourceId(29))
        );
        assert!(!menu.is_open());
    }

    #[test]
    fn dragging_and_stale_presses_cannot_select_a_different_display() {
        let mut menu = chooser();
        menu.hide();
        assert_eq!(menu.event(Input::Motion(320, 2), true), Action::Pass);
        assert_eq!(menu.event(Input::Press(1, 320, 2), true), Action::Pass);
        open(&mut menu);
        assert_eq!(menu.event(Input::Press(1, 320, 90), false), Action::Release);
        assert_eq!(
            menu.event(Input::Release(1, 320, 130), false),
            Action::Consume
        );
        assert!(menu.is_open());
        menu.event(Input::Press(1, 320, 90), false);
        menu.resize((500, 400));
        assert!(!menu.is_open());
        assert_eq!(menu.event(Input::Release(1, 320, 90), false), Action::Pass);
        open(&mut menu);
        assert_eq!(
            menu.event(Input::Key(keysyms::KEY_Escape, true), false),
            Action::Consume
        );
        assert!(!menu.is_open());
    }
}
