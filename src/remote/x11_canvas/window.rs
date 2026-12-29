//! X11 ownership, submission and input for the Remote Control windows.
use super::Canvas;
use crate::remote::{
    RemoteResult,
    canvas::{Event, Layout, Role, Window},
};
use nix::poll::{PollFd, PollFlags, poll};
use std::{
    io,
    os::fd::AsFd,
    time::{Duration, Instant},
};
use x11rb::connection::Connection;
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, GrabMode, GrabStatus,
    InputFocus, KeyButMask, NotifyMode, PropMode, WindowClass,
};
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConfigureWindowAux};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
fn invalid(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}
pub(crate) struct Surface {
    conn: RustConnection,
    window: u32,
    focus_handoff: Option<(u32, Instant)>,
    gc: u32,
    wm_delete: u32,
    monitor: (i16, i16, u16, u16),
    depth: u8,
    masks: [u32; 3],
    mapping: Vec<u32>,
    keysyms_per_keycode: usize,
    min_keycode: u8,
    num_lock_mask: u16,
    level_three_mask: u16,
    role: Role,
    previous_focus: u32,
}
fn set_window_title(conn: &RustConnection, window: u32, title: &str) -> RemoteResult<()> {
    // WM_NAME / STRING is Latin-1. Publish the exact UTF-8 title for
    // task switchers and accessibility tools that support EWMH.
    let legacy_title: Vec<_> = title
        .chars()
        .map(|ch| u8::try_from(ch as u32).unwrap_or(b'?'))
        .collect();
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        &legacy_title,
    )?;
    let name = conn.intern_atom(false, b"_NET_WM_NAME")?.reply()?.atom;
    let utf8 = conn.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
    conn.change_property8(PropMode::REPLACE, window, name, utf8, title.as_bytes())?;
    Ok(())
}

fn placement_monitor(
    conn: &RustConnection,
    root: u32,
    width: u16,
    height: u16,
) -> (i16, i16, u16, u16) {
    use x11rb::protocol::randr::ConnectionExt as _;
    let fallback = (0, 0, width, height);
    let Some(reply) = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return fallback;
    };
    let point = conn
        .query_pointer(root)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| (i32::from(reply.root_x), i32::from(reply.root_y)));
    reply
        .monitors
        .iter()
        .filter(|monitor| monitor.width > 0 && monitor.height > 0)
        .find(|monitor| {
            point.is_some_and(|(x, y)| {
                x >= i32::from(monitor.x)
                    && y >= i32::from(monitor.y)
                    && x < i32::from(monitor.x) + i32::from(monitor.width)
                    && y < i32::from(monitor.y) + i32::from(monitor.height)
            })
        })
        .or_else(|| reply.monitors.iter().find(|monitor| monitor.primary))
        .map(|monitor| (monitor.x, monitor.y, monitor.width, monitor.height))
        .unwrap_or(fallback)
}

impl Surface {
    pub(crate) fn open(title: &str, role: Role, layout: &mut Layout<'_>) -> RemoteResult<Self> {
        let (conn, screen_index) = xbar_core::x11_connection::connect(None)?;
        let screen = &conn.setup().roots[screen_index];
        let monitor = placement_monitor(
            &conn,
            screen.root,
            screen.width_in_pixels,
            screen.height_in_pixels,
        );

        let (width, height) = layout(monitor.2, monitor.3)?;
        let depth = screen.root_depth;
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == screen.root_visual)
            .ok_or_else(|| invalid("missing X11 root visual"))?;
        let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
        if masks.contains(&0) {
            return Err(invalid("remote surface needs an RGB X11 visual").into());
        }
        let root = screen.root;
        let window = conn.generate_id()?;
        let gc = conn.generate_id()?;
        conn.create_window(
            depth,
            window,
            root,
            (i32::from(monitor.0) + (i32::from(monitor.2) - width as i32).max(0) / 2)
                .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            (i32::from(monitor.1) + (i32::from(monitor.3) - height as i32).max(0) / 2)
                .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            width as u16,
            height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(1).event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::LEAVE_WINDOW
                    | EventMask::FOCUS_CHANGE
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        )?
        .check()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?.check()?;
        set_window_title(&conn, window, title)?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"jwm-remote-hub\0JwmRemoteHub\0",
        )?;
        let protocols = conn.intern_atom(false, b"WM_PROTOCOLS")?.reply()?.atom;
        let wm_delete = conn.intern_atom(false, b"WM_DELETE_WINDOW")?.reply()?.atom;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            protocols,
            AtomEnum::ATOM,
            &[wm_delete],
        )?;
        conn.map_window(window)?.check()?;
        let acquire = !matches!(role, Role::Sharing | Role::Waiting);
        if acquire {
            // A launcher may still own the passive grab until the user lets go of
            // the shortcut. Wait briefly without accepting any prompt input.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(850);
            loop {
                let status = conn
                    .grab_keyboard(
                        false,
                        window,
                        x11rb::CURRENT_TIME,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )?
                    .reply()?
                    .status;
                if status == GrabStatus::SUCCESS {
                    break;
                }
                if status != GrabStatus::ALREADY_GRABBED || std::time::Instant::now() >= deadline {
                    return Err(
                        io::Error::other("remote surface could not acquire the keyboard").into(),
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        }
        if role != Role::Sharing {
            conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
                .check()?;
        }
        // The launcher handoff is complete. An open picker must not reserve
        // the keyboard against JWM's lock shortcut or idle lock. Only a
        // password prompt needs exclusive input to prevent accidental typing
        // into another application.
        if acquire && role != Role::Secret {
            conn.ungrab_keyboard(x11rb::CURRENT_TIME)?.check()?;
        }
        let min_keycode = conn.setup().min_keycode;
        let count = conn.setup().max_keycode - min_keycode + 1;
        let keyboard = conn.get_keyboard_mapping(min_keycode, count)?.reply()?;
        let modifiers = conn.get_modifier_mapping()?.reply()?;
        let per_modifier = usize::from(modifiers.keycodes_per_modifier());
        let modifier_mask = |wanted: &[u32]| {
            if per_modifier == 0 {
                return 0;
            }
            modifiers
                .keycodes
                .chunks(per_modifier)
                .enumerate()
                .fold(0, |mask, (index, codes)| {
                    let matches = codes
                        .iter()
                        .filter(|code| **code >= min_keycode)
                        .any(|code| {
                            let start = usize::from(*code - min_keycode)
                                * usize::from(keyboard.keysyms_per_keycode);
                            keyboard
                                .keysyms
                                .get(start..start + usize::from(keyboard.keysyms_per_keycode))
                                .is_some_and(|symbols| {
                                    symbols.iter().any(|symbol| wanted.contains(symbol))
                                })
                        });
                    if matches { mask | (1 << index) } else { mask }
                })
        };
        let num_lock_mask = modifier_mask(&[0xff7f]);
        let level_three_mask = modifier_mask(&[0xff7e, 0xfe03]);

        let previous_focus = if role == Role::Sharing {
            conn.get_input_focus()?.reply()?.focus
        } else {
            0
        };
        Ok(Self {
            conn,
            window,
            focus_handoff: (acquire && role != Role::Secret).then(|| (root, Instant::now())),
            gc,
            wm_delete,
            monitor,
            depth,
            masks,
            role,
            previous_focus,
            mapping: keyboard.keysyms,
            keysyms_per_keycode: usize::from(keyboard.keysyms_per_keycode),
            min_keycode,
            num_lock_mask,
            level_three_mask,
        })
    }
    // The previous dialog's unmap can produce a delayed EnterNotify on
    // the root. A focus-follows-mouse WM may then set focus to the empty
    // desktop after this dialog has already opened under the pointer.
    // Recover once during handoff, never from another window or a grab.
    fn keep_dialog_focus(&mut self) -> RemoteResult<bool> {
        // X11 can also send a pointer-detail FocusOut to the new
        // keyboard target itself when focus changes from its ancestor.
        let current = self.conn.get_input_focus()?.reply()?.focus;
        if current == self.window {
            return Ok(true);
        }
        let Some((root, started)) = self.focus_handoff.take() else {
            return Ok(false);
        };
        if current != root
            || started.elapsed() > Duration::from_millis(300)
            || self.conn.query_pointer(root)?.reply()?.child != self.window
        {
            return Ok(false);
        }
        self.conn
            .set_input_focus(InputFocus::PARENT, self.window, x11rb::CURRENT_TIME)?
            .check()?;
        Ok(true)
    }

    fn raw_event(&self, timeout: Option<u16>) -> RemoteResult<Option<XEvent>> {
        let Some(timeout) = timeout else {
            return Ok(Some(self.conn.wait_for_event()?));
        };
        if let Some(event) = self.conn.poll_for_event()? {
            return Ok(Some(event));
        }
        let mut fds = [PollFd::new(self.conn.stream().as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, timeout) {
            Ok(_) | Err(nix::errno::Errno::EINTR) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    fn key(&self, event: x11rb::protocol::xproto::KeyPressEvent) -> Option<Event> {
        // A launcher may release its grab before Alt/Super is
        // up. Never turn a remaining WM chord into a local
        // Return, Tab or shortcut, including on confirmations.
        if event.state.intersects(KeyButMask::MOD1 | KeyButMask::MOD4) {
            return None;
        }
        let code = usize::from(event.detail.saturating_sub(self.min_keycode));
        let offset = code * self.keysyms_per_keycode;
        let shift = event.state.contains(KeyButMask::SHIFT);
        let mods = u16::from(event.state);
        let group = if mods & self.level_three_mask != 0 && self.keysyms_per_keycode >= 4 {
            2
        } else {
            0
        };
        let symbols = self
            .mapping
            .get(offset..offset + self.keysyms_per_keycode)
            .unwrap_or_default();
        let base = symbols.get(group).copied().unwrap_or(0);
        let upper = symbols
            .get(group + 1)
            .copied()
            .filter(|value| *value != 0)
            .unwrap_or(base);
        let keypad = (0xff80..=0xffbd).contains(&upper);
        let shifted = if keypad && mods & self.num_lock_mask != 0 {
            !shift
        } else {
            shift
        };
        let mut symbol = if shifted { upper } else { base };
        if event.state.contains(KeyButMask::LOCK)
            && ((b'a' as u32..=b'z' as u32).contains(&base)
                || (b'A' as u32..=b'Z' as u32).contains(&base))
        {
            symbol = if shift {
                (base as u8).to_ascii_lowercase() as u32
            } else {
                (base as u8).to_ascii_uppercase() as u32
            };
        }

        Some(Event::Key {
            base,
            symbol,
            shift,
            control: event.state.contains(KeyButMask::CONTROL),
        })
    }

    fn translate_event(&mut self, event: XEvent, polling: bool) -> RemoteResult<Option<Event>> {
        Ok(match event {
            XEvent::Expose(e) if e.count == 0 => Some(Event::Redraw),
            XEvent::ClientMessage(e) if e.data.as_data32()[0] == self.wm_delete => {
                Some(Event::Close)
            }
            XEvent::DestroyNotify(_) => Some(Event::Close),
            XEvent::UnmapNotify(_) if self.role == Role::Sharing => Some(Event::Close),
            XEvent::FocusOut(e) if self.role != Role::Sharing => Some(Event::FocusOut {
                lost: e.mode == NotifyMode::NORMAL && (polling || !self.keep_dialog_focus()?),
            }),
            XEvent::MotionNotify(e) => Some(Event::Motion(e.event_x, e.event_y)),
            XEvent::LeaveNotify(_) => Some(Event::Leave),
            XEvent::ButtonPress(e) => Some(Event::Button {
                detail: e.detail,
                pressed: true,
                x: e.event_x,
                y: e.event_y,
                time: e.time,
            }),
            XEvent::ButtonRelease(e) => Some(Event::Button {
                detail: e.detail,
                pressed: false,
                x: e.event_x,
                y: e.event_y,
                time: e.time,
            }),
            XEvent::KeyPress(e) => self.key(e),
            _ => None,
        })
    }
}

impl Window for Surface {
    fn next_event(&mut self, timeout_ms: Option<u16>) -> RemoteResult<Option<Event>> {
        if timeout_ms == Some(0) {
            // Don't let an ignored native event hide a queued close or Esc.
            // Never query or reclaim focus in a nonblocking poll.
            for _ in 0..64 {
                let Some(event) = self.conn.poll_for_event()? else {
                    break;
                };
                if let Some(event) = self.translate_event(event, true)? {
                    return Ok(Some(event));
                }
            }
            return Ok(None);
        }
        let Some(event) = self.raw_event(timeout_ms)? else {
            return Ok(None);
        };
        self.translate_event(event, false)
    }
    fn focus_click(&self, time: u32) -> RemoteResult<()> {
        self.conn
            .set_input_focus(InputFocus::PARENT, self.window, time)?;
        Ok(())
    }
    fn draw(&mut self, canvas: &Canvas<'_>) -> RemoteResult<()> {
        canvas.upload(&self.conn, self.window, self.gc, self.depth, self.masks)?;
        self.conn.flush()?;
        Ok(())
    }
    fn title(&self, title: &str) -> RemoteResult<()> {
        set_window_title(&self.conn, self.window, title)
    }
    fn focus_invitation(&mut self) -> RemoteResult<()> {
        self.conn
            .set_input_focus(InputFocus::PARENT, self.window, x11rb::CURRENT_TIME)?
            .check()?;
        Ok(())
    }
    fn status_strip(&mut self, (width, height): (usize, usize)) -> RemoteResult<()> {
        let d = &*self;
        let c = &d.conn;
        c.change_window_attributes(
            d.window,
            &ChangeWindowAttributesAux::new().background_pixel(0),
        )?;
        c.clear_area(false, d.window, 0, 0, 0, 0)?.check()?;
        if c.get_input_focus()?.reply()?.focus == d.window {
            let restore =
                c.set_input_focus(InputFocus::PARENT, self.previous_focus, x11rb::CURRENT_TIME)?;
            if restore.check().is_err() {
                // The previous window may have closed while waiting.
                c.set_input_focus(
                    InputFocus::PARENT,
                    u32::from(InputFocus::POINTER_ROOT),
                    x11rb::CURRENT_TIME,
                )?
                .check()?;
            }
        }
        let (x, y, w, _) = d.monitor;
        let gap = (usize::from(w) - width).min(16);
        let bounds = ConfigureWindowAux::new()
            .x(i32::from(x) + i32::from(w) - (width + gap) as i32)
            .y(i32::from(y) + 40)
            .width(width as u32)
            .height(height as u32);
        c.configure_window(d.window, &bounds)?.check()?;
        Ok(())
    }

    fn dismiss(&mut self) -> RemoteResult<()> {
        let d = &*self;
        if d.conn.get_input_focus()?.reply()?.focus == d.window {
            let _ = d
                .conn
                .set_input_focus(InputFocus::PARENT, self.previous_focus, x11rb::CURRENT_TIME)?
                .check();
        }
        let _ = d.conn.unmap_window(d.window)?.check();
        Ok(())
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        if self.role == Role::Secret {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.flush();
    }
}
