//! A local child of the X11 viewer, outside the video backing pixmap. Keep
//! pointer events on the viewer so hit testing also works during a grab.
use super::*;
use crate::remote::display_menu::{Action, DisplayMenu, Input};
use crate::remote::source_session::SourceId;
use crate::remote::source_wire::SourceCatalog;
use x11rb::protocol::xproto::ConfigureWindowAux;
use xkbcommon::xkb::keysyms;

pub(super) struct Menu {
    model: DisplayMenu,
    window: Window,
    mapped: bool,
    masks: [u32; 3],
    keys: Vec<u32>,
}

impl Menu {
    fn new(viewer: &Viewer, catalog: &SourceCatalog) -> RemoteResult<Self> {
        let conn = &viewer.conn;
        let screen = &conn.setup().roots[viewer.cursor_screen];
        let (_, visual) = find_visual(screen, screen.root_visual)
            .ok_or_else(|| invalid_data("missing viewer visual"))?;
        let window = conn.generate_id()?;
        let mut menu = Self {
            window,
            model: DisplayMenu::new(catalog, (viewer.width, viewer.height)),
            mapped: false,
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

    pub(super) fn hide(&mut self) {
        self.model.hide();
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.model.hide_at
    }

    fn event(&mut self, event: &Event, parent: Window, dragging: bool) -> Action {
        let input = match event {
            Event::ConfigureNotify(e) if e.window == parent => {
                self.model.resize((e.width, e.height));
                return Action::Pass;
            }
            Event::UnmapNotify(e) if e.window == parent => {
                self.hide();
                return Action::Pass;
            }
            Event::FocusOut(e) if e.event == parent && e.mode == NotifyMode::NORMAL => {
                self.hide();
                return Action::Pass;
            }
            Event::Expose(e) if e.window == self.window => {
                self.model.repaint();
                return Action::Consume;
            }
            Event::KeyPress(e)
                if e.event == parent
                    && self.keys[e.detail as usize] == keysyms::KEY_r
                    && toggle_modifiers_match(e.state, KeyButMask::MOD4 | KeyButMask::SHIFT) =>
            {
                Input::Next
            }
            Event::MotionNotify(e) if e.event == parent => Input::Motion(e.event_x, e.event_y),
            Event::LeaveNotify(e)
                if e.event == parent
                    && e.detail != x11rb::protocol::xproto::NotifyDetail::INFERIOR =>
            {
                Input::Leave
            }
            Event::ButtonPress(e) if e.event == parent => {
                Input::Press(e.detail, e.event_x, e.event_y)
            }
            Event::ButtonRelease(e) if e.event == parent => {
                Input::Release(e.detail, e.event_x, e.event_y)
            }
            Event::KeyPress(e) if e.event == parent => {
                Input::Key(self.keys[e.detail as usize], true)
            }
            Event::KeyRelease(e) if e.event == parent => {
                Input::Key(self.keys[e.detail as usize], false)
            }
            _ => return Action::Pass,
        };
        self.model.event(input, dragging)
    }

    fn paint(&mut self, conn: &RustConnection, gc: Gcontext, depth: u8) -> RemoteResult<()> {
        if !self.model.needs_paint() {
            return Ok(());
        }
        let Some((left, c)) = self.model.paint(None) else {
            if self.mapped {
                conn.unmap_window(self.window)?;
                self.mapped = false;
                conn.flush()?;
            }
            return Ok(());
        };
        conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(left)
                .width(c.width as u32)
                .height(c.height as u32),
        )?;
        if !self.mapped {
            conn.map_window(self.window)?;
            self.mapped = true;
        }
        c.upload(conn, self.window, gc, depth, self.masks)?;
        conn.flush()?;
        Ok(())
    }
}

impl Viewer {
    pub(crate) fn update_display_menu(&mut self, catalog: &SourceCatalog) {
        if self.embedded_parent.is_some() {
            return;
        }
        if !catalog
            .entries
            .iter()
            .any(|entry| entry.id == catalog.current.source)
        {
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
            menu.model.update(catalog, (self.width, self.height));
            self.paint_display_menu();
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
        if menu.model.is_open()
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
