//! A local child of the X11 viewer, outside the video backing pixmap. Keep
//! pointer events on the viewer so hit testing also works during a grab.
use super::*;
use crate::config::Config;
use crate::remote::source_session::SourceId;
use crate::remote::source_wire::{SourceCatalog, SourceEntry};
use crate::remote::x11_canvas::Canvas;
use x11rb::protocol::xproto::ConfigureWindowAux;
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
    left: usize,
    width: usize,
    rows: usize,
}

impl Layout {
    fn new((w, h): (u16, u16), count: usize) -> Option<Self> {
        let width = WIDTH.min(w.into());
        let rows = usize::from(h).saturating_sub(HEADER + FOOTER) / ROW;
        (width >= 180 && rows > 0).then(|| Self {
            left: (usize::from(w) - width) / 2,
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
        let y = usize::try_from(y).ok()?;
        if !(self.left..self.left + self.width).contains(&usize::try_from(x).ok()?)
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Pass,
    Consume,
    Release,
    Select(SourceId),
    Cycle,
}

pub(super) struct Menu {
    window: Window,
    entries: Vec<SourceEntry>,
    current: usize,
    layout: Option<Layout>,
    mapped: bool,
    visible: bool,
    open: bool,
    focus: usize,
    offset: usize,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    dirty: bool,
    pub(super) hide_at: Option<Instant>,
    palette: ShellPalette,
    font: String,
    masks: [u32; 3],
    keys: Vec<u32>,
}

impl Menu {
    fn new(viewer: &Viewer, catalog: &SourceCatalog) -> RemoteResult<Self> {
        let conn = &viewer.conn;
        let screen = &conn.setup().roots[viewer.cursor_screen];
        let (_, visual) = find_visual(screen, screen.root_visual)
            .ok_or_else(|| invalid_data("missing viewer visual"))?;
        let config = Config::load_from_file(Config::resolve_load_path()).unwrap_or_default();
        let window = conn.generate_id()?;
        let mut menu = Self {
            window,
            entries: catalog.entries.clone(),
            current: 0,
            layout: Layout::new((viewer.width, viewer.height), catalog.entries.len()),
            mapped: false,
            visible: false,
            open: false,
            focus: 0,
            offset: 0,
            hover: None,
            pressed: None,
            dirty: true,
            hide_at: None,
            palette: ShellPalette::for_dark(!matches!(config.ui_theme(), "glass" | "paper")),
            font: config.system_ui_font().to_owned(),
            masks: [visual.red_mask, visual.green_mask, visual.blue_mask],
            keys: vec![0; 256],
        };
        menu.refresh_keys(conn)?;
        conn.create_window(
            viewer.depth,
            window,
            viewer.window,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().event_mask(EventMask::EXPOSURE),
        )?
        .check()?;
        Ok(menu)
    }

    pub(super) fn refresh_keys(&mut self, conn: &RustConnection) -> RemoteResult<()> {
        let min = conn.setup().min_keycode;
        let count = conn
            .setup()
            .max_keycode
            .saturating_sub(min)
            .saturating_add(1);
        let mapping = conn.get_keyboard_mapping(min, count)?.reply()?;
        self.keys.fill(0);
        for (slot, group) in self.keys[usize::from(min)..].iter_mut().zip(
            mapping
                .keysyms
                .chunks(usize::from(mapping.keysyms_per_keycode).max(1)),
        ) {
            *slot = group[0];
        }
        Ok(())
    }

    fn show(&mut self, current: usize) {
        self.hide();
        self.visible = true;
        self.current = current;
        self.focus = current;
        self.hide_at = Some(Instant::now() + Duration::from_secs(4));
    }

    pub(super) fn hide(&mut self) {
        self.visible = false;
        self.open = false;
        self.pressed = None;
        self.hover = None;
        self.hide_at = None;
        self.dirty = true;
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

    fn event(&mut self, event: &Event, parent: Window, dragging: bool) -> Action {
        match event {
            Event::ConfigureNotify(e) if e.window == parent => {
                let next = Layout::new((e.width, e.height), self.entries.len());
                if next != self.layout {
                    self.hide();
                    self.layout = next;
                }
            }
            Event::UnmapNotify(e) if e.window == parent => self.hide(),
            Event::FocusOut(e) if e.event == parent && e.mode == NotifyMode::NORMAL => self.hide(),
            Event::Expose(e) if e.window == self.window => {
                self.dirty = true;
                return Action::Consume;
            }
            Event::KeyPress(e)
                if e.event == parent
                    && self.keys[e.detail as usize] == keysyms::KEY_r
                    && toggle_modifiers_match(e.state, KeyButMask::MOD4 | KeyButMask::SHIFT) =>
            {
                if self.entries.len() == 1 {
                    self.show(0);
                    return Action::Release;
                }
                self.hide();
                return Action::Cycle;
            }
            _ => {}
        }
        let Some(layout) = self.layout else {
            return Action::Pass;
        };
        if self.entries.len() == 1 {
            if self.visible && matches!(event, Event::ButtonPress(e) if e.event == parent) {
                self.hide();
                return Action::Consume;
            }
            return Action::Pass;
        }
        match event {
            Event::MotionNotify(e) if e.event == parent && !dragging => {
                let hit = layout.hit(e.event_x, e.event_y, self.open, self.offset);
                if !self.visible && hit == Some(Hit::Header) && e.event_y < 6 {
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
            Event::LeaveNotify(e)
                if e.event == parent
                    && !self.open
                    && e.detail != x11rb::protocol::xproto::NotifyDetail::INFERIOR =>
            {
                self.hide();
            }
            Event::ButtonPress(e) if e.event == parent && self.visible && !dragging => {
                let hit = layout.hit(e.event_x, e.event_y, self.open, self.offset);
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
                if self.open && matches!(e.detail, 4 | 5) {
                    self.offset = if e.detail == 4 {
                        self.offset.saturating_sub(1)
                    } else {
                        (self.offset + 1).min(self.entries.len() - layout.rows)
                    };
                    self.hover = layout.hit(e.event_x, e.event_y, true, self.offset);
                    self.focus = self.focus.clamp(self.offset, self.offset + layout.rows - 1);
                    self.pressed = None;
                } else if e.detail == 1 {
                    self.pressed = hit;
                    return Action::Release;
                }
                return Action::Consume;
            }
            Event::ButtonRelease(e)
                if e.event == parent && (self.pressed.is_some() || self.open) =>
            {
                if e.detail == 1 {
                    self.dirty = true;
                    let hit = layout.hit(e.event_x, e.event_y, self.open, self.offset);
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
            Event::KeyPress(e) if e.event == parent && self.open => {
                self.pressed = None;
                self.hover = None;
                let n = self.entries.len();
                match self.keys[e.detail as usize] {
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
            Event::KeyRelease(e) if e.event == parent && self.open => return Action::Consume,
            _ => {}
        }
        Action::Pass
    }

    fn paint(&mut self, conn: &RustConnection, gc: Gcontext, depth: u8) -> RemoteResult<()> {
        if self.hide_at.is_some_and(|at| Instant::now() >= at) {
            self.hide();
        }
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let Some(layout) = self.layout.filter(|_| self.visible) else {
            if self.mapped {
                conn.unmap_window(self.window)?;
                self.mapped = false;
                conn.flush()?;
            }
            return Ok(());
        };
        let w = layout.width;
        let single = self.entries.len() == 1;
        let h = if single { 68 } else { layout.height(self.open) };
        let p = self.palette;
        let mut c = Canvas::new(w, h, p.panel, &self.font);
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
        conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(layout.left as i32)
                .width(w as u32)
                .height(h as u32),
        )?;
        if !self.mapped {
            conn.map_window(self.window)?;
            self.mapped = true;
        }
        c.upload(conn, self.window, gc, depth, self.masks)?;
        conn.flush()?;
        Ok(())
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

impl Viewer {
    pub(crate) fn update_display_menu(&mut self, catalog: &SourceCatalog) {
        if self.embedded_parent.is_some() {
            return;
        }
        let Some(index) = catalog
            .entries
            .iter()
            .position(|entry| entry.id == catalog.current.source)
        else {
            return;
        };
        if self.display_menu.is_none() {
            match Menu::new(self, catalog) {
                Ok(menu) => self.display_menu = Some(Box::new(menu)),
                Err(error) => {
                    eprintln!("jwm-remote: display menu unavailable: {error}");
                    return;
                }
            }
        }
        if let Some(menu) = self.display_menu.as_mut() {
            menu.layout = Layout::new((self.width, self.height), catalog.entries.len());
            if catalog.entries.len() > 1 {
                menu.show(index);
                self.paint_display_menu();
            }
        }
    }

    pub(super) fn paint_display_menu(&mut self) {
        if let Some(menu) = &mut self.display_menu
            && let Err(error) = menu.paint(&self.conn, self.gc, self.depth)
        {
            eprintln!("jwm-remote: display menu unavailable: {error}");
            self.remove_display_menu();
        }
    }

    pub(super) fn remove_display_menu(&mut self) {
        if let Some(menu) = self.display_menu.take() {
            let _ = self.conn.destroy_window(menu.window);
            let _ = self.conn.flush();
        }
        self.display_choice = None;
    }

    pub(crate) fn take_display_choice(&mut self) -> Option<SourceId> {
        self.display_choice.take()
    }

    pub(super) fn display_menu_event(
        &mut self,
        event: &Event,
        result: &mut Vec<ViewerEvent>,
    ) -> RemoteResult<bool> {
        let Some(menu) = self.display_menu.as_mut() else {
            return Ok(false);
        };
        if self.source_switching
            || matches!(event, Event::KeyPress(e) if self.keyboard.held.contains(&e.detail))
        {
            return Ok(false);
        }
        // Preserve the existing release, source-cycle and clipboard safety
        // chords even while the menu owns ordinary navigation keys.
        if menu.open
            && let Event::KeyPress(e) = event
            && e.event == self.window
            && self.escape_keycodes.contains(&e.detail)
            && (escape_modifiers_match(e.state)
                || source_cycle_modifiers_match(e.state)
                || clipboard_narrow_modifiers_match(e.state))
        {
            menu.hide();
            return Ok(false);
        }
        let action = menu.event(event, self.window, self.held_buttons.drag_held());
        if matches!(action, Action::Release | Action::Select(_) | Action::Cycle) {
            if let Event::KeyPress(key) = event {
                self.local_shortcuts.held.insert(key.detail);
            }
            self.seamless_suspended = true;
            self.release_for_close(result)?;
            if action != Action::Release {
                if let Action::Select(id) = action {
                    self.display_choice = Some(id);
                }
                self.source_switching = true;
                result.push(ViewerEvent::CycleSource);
            }
        }
        Ok(action != Action::Pass)
    }
}

#[cfg(test)]
mod tests {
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
        let layout = Layout::new((640, 165), 32).unwrap();
        assert_eq!(layout.rows, 2);
        let x = layout.left as i16;
        assert_eq!(layout.hit(x - 1, 0, true, 30), None);
        assert_eq!(layout.hit(x, 0, true, 30), Some(Hit::Header));
        assert_eq!(layout.hit(x, 38, false, 30), None);
        assert_eq!(layout.hit(x, 38, true, 30), Some(Hit::Row(30)));
        assert_eq!(layout.hit(x, 113, true, 30), Some(Hit::Row(31)));
        assert_eq!(layout.hit(x, 114, true, 30), Some(Hit::Panel));
        assert_eq!(layout.hit(x, 148, true, 30), None);
        assert!(Layout::new((160, 120), 2).is_none());
        assert!(Layout::new((180, 100), 2).is_none());
    }
}
