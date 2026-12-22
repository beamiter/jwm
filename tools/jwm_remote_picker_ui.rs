//! JWM's native Remote Control surface and OpenSSH prompts.

use clap::ValueEnum as _;
use jwm::config::Config;
use jwm::remote::RemoteResult;
use jwm::remote::quality::StreamQuality;
use jwm::remote::x11_canvas::Canvas;
use std::io;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, GrabMode, GrabStatus,
    InputFocus, KeyButMask, NotifyMode, PropMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use xbar_core::components::Interaction;
use xbar_core::shell_palette::ShellPalette;
use zeroize::{Zeroize, Zeroizing};

#[path = "jwm_remote_phone_window.rs"]
mod phone_window;
pub use phone_window::{PhoneCode, PhoneWindow};

#[path = "jwm_remote_hub.rs"]
mod hub;
use crate::access_ui::CopyPreset;
use crate::checks::Computer;
use hub::{Hit, Hub};

pub enum Selection {
    Open(usize),
    View(usize),
    Copies(usize, CopyPreset),
    Options(usize),
    Guide,
}

const PAD: usize = 28;
const ROW: usize = 62;
const TOP: usize = 132;
const FOOT: usize = 62;
const MAX_INPUT: usize = 2048;

pub fn monitor_choice(monitor: &jwm::remote::x11_capture::ActiveMonitor) -> String {
    format!(
        "Only {}  |  {} × {}{}",
        monitor.name,
        monitor.size.0,
        monitor.size.1,
        if monitor.primary { "  ·  Primary" } else { "" }
    )
}

pub fn choose(title: &str, rows: &[String]) -> RemoteResult<Option<usize>> {
    choose_at(title, rows, 0)
}

pub fn choose_at(title: &str, rows: &[String], selected: usize) -> RemoteResult<Option<usize>> {
    choose_with_shortcuts(title, rows, selected, vec![])
}

/// Use the same Ctrl bindings in the Hub and in nested device lists.
pub fn choose_with_shortcuts(
    title: &str,
    rows: &[String],
    selected: usize,
    shortcuts: Vec<(usize, u8, &'static str)>,
) -> RemoteResult<Option<usize>> {
    if rows.is_empty() {
        return Ok(None);
    }
    let mut dialog = choices(title, rows, selected, false)?;
    dialog.shortcuts = shortcuts;
    match dialog.run(&[])? {
        Answer::Choice(index) => Ok(Some(index)),
        _ => Ok(None),
    }
}

fn choices<'a>(
    title: &'a str,
    rows: &'a [String],
    selected: usize,
    hub: bool,
) -> RemoteResult<Dialog<'a>> {
    if rows.len() > 520 {
        return Err(invalid("at most 520 remote choices are supported").into());
    }
    for row in rows {
        validate_line(row)?;
    }
    let mut dialog = Dialog::with_layout(title, Mode::Choose(rows), hub)?;
    dialog.move_selection(selected as isize);
    Ok(dialog)
}

/// The first rows are computers. Quality controls edit those rows in-place,
/// retaining the current filter, scroll position and keyboard focus.
pub fn choose_computer(
    rows: &[String],
    computers: Vec<Computer>,
    qualities: &mut [StreamQuality],
    shortcuts: Vec<(usize, u8, &'static str)>,
    resume: Option<usize>,
    mut save: impl FnMut(usize, StreamQuality) -> RemoteResult<()>,
) -> RemoteResult<Option<Selection>> {
    let mut dialog = choices("Remote Control", rows, 0, true)?;
    dialog.hub = Some(Hub::new(computers, resume));
    dialog.selected = resume.unwrap_or_default();
    dialog.filter();
    dialog.shortcuts = shortcuts;
    loop {
        match dialog.run(qualities)? {
            Answer::Quality(index, step) => {
                let presets = StreamQuality::value_variants();
                let current = presets.iter().position(|p| *p == qualities[index]).unwrap();
                let next = (current as isize + step).rem_euclid(presets.len() as isize) as usize;
                match save(index, presets[next]) {
                    Ok(()) => {
                        qualities[index] = presets[next];
                        dialog.quality_error = None;
                    }
                    Err(error) => {
                        dialog.quality_error =
                            Some(format!("Could not save image quality: {error}"));
                    }
                }
            }
            Answer::Choice(index) => return Ok(Some(Selection::Open(index))),
            Answer::View(index) => return Ok(Some(Selection::View(index))),
            Answer::Copies(index, preset) => return Ok(Some(Selection::Copies(index, preset))),
            Answer::Options(index) => return Ok(Some(Selection::Options(index))),
            Answer::Guide => return Ok(Some(Selection::Guide)),
            _ => return Ok(None),
        }
    }
}

pub fn prompt(title: &str, initial: &str) -> RemoteResult<Option<String>> {
    validate_line(initial)?;
    match Dialog::new(
        title,
        Mode::Input {
            message: "",
            secret: false,
            initial,
        },
    )?
    .run(&[])?
    {
        Answer::Text(mut value) => Ok(Some(std::mem::take(&mut *value))),
        _ => Ok(None),
    }
}

pub fn secret_prompt(title: &str, message: &str) -> RemoteResult<Option<Zeroizing<String>>> {
    match Dialog::new(
        title,
        Mode::Input {
            message,
            secret: true,
            initial: "",
        },
    )?
    .run(&[])?
    {
        Answer::Text(value) => Ok(Some(value)),
        _ => Ok(None),
    }
}

pub fn confirm(title: &str, message: &str) -> RemoteResult<bool> {
    confirm_action(title, message, "Trust and continue")
}

pub fn confirm_action(title: &str, message: &str, action: &str) -> RemoteResult<bool> {
    confirm_choice(title, message, "Cancel", action)
}

pub fn confirm_choice(title: &str, message: &str, back: &str, action: &str) -> RemoteResult<bool> {
    Ok(matches!(
        Dialog::new(title, Mode::Confirm(message, back, action))?.run(&[])?,
        Answer::Confirmed
    ))
}

pub fn notice(title: &str, message: &str) -> RemoteResult<()> {
    Dialog::new(title, Mode::Notice(message))?.run(&[])?;
    Ok(())
}

/// Display a cancellable check without grabbing the keyboard while the network
/// is pending. The caller owns the worker and timeout. `check` must not block.
pub fn wait_for<T>(
    title: &str,
    message: &str,
    mut check: impl FnMut() -> Option<T>,
) -> RemoteResult<Option<T>> {
    if !super::phone::can_return_to_hub() {
        return Ok(None);
    }
    if let Some(result) = check() {
        return Ok(Some(result));
    }
    let mut result = None;
    let mut last_lock_check = Instant::now();
    Dialog::new(title, Mode::Waiting(message))?.run_until(&[], || {
        if last_lock_check.elapsed() >= Duration::from_millis(500) {
            if !super::phone::can_return_to_hub() {
                return true;
            }
            last_lock_check = Instant::now();
        }
        result = check();
        result.is_some()
    })?;
    Ok(result)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn validate_line(text: &str) -> io::Result<()> {
    if text.len() > MAX_INPUT || text.chars().any(char::is_control) {
        return Err(invalid("remote dialog text must be a bounded single line"));
    }
    Ok(())
}

enum Mode<'a> {
    Choose(&'a [String]),
    Input {
        message: &'a str,
        secret: bool,
        initial: &'a str,
    },
    Confirm(&'a str, &'a str, &'a str),
    Notice(&'a str),
    Waiting(&'a str),
    // Has its own non-blocking event loop alongside the phone session.
    Phone,
}
enum Answer {
    Cancelled,
    Choice(usize),
    Quality(usize, isize),
    Options(usize),
    View(usize),
    Copies(usize, CopyPreset),
    Guide,
    Text(Zeroizing<String>),
    Confirmed,
}

struct Dialog<'a> {
    conn: RustConnection,
    window: u32,
    focus_handoff: Option<(u32, Instant)>,
    gc: u32,
    wm_delete: u32,
    monitor: (i16, i16, u16, u16),
    width: usize,
    height: usize,
    depth: u8,
    masks: [u32; 3],
    title: &'a str,
    mode: Mode<'a>,
    typed: Zeroizing<String>,
    matches: Vec<usize>,
    selected: usize,
    first: usize,
    accept: bool,
    message_lines: Vec<String>,
    message_offset: usize,
    mapping: Vec<u32>,
    keysyms_per_keycode: usize,
    min_keycode: u8,
    num_lock_mask: u16,
    level_three_mask: u16,
    font: String,
    palette: ShellPalette,
    quality_error: Option<String>,
    // Pinned actions target the same searchable rows as keyboard navigation.
    shortcuts: Vec<(usize, u8, &'static str)>,
    pressed: Option<Hit>,
    hover: Option<Hit>,
    hub: Option<Hub>,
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

impl<'a> Dialog<'a> {
    fn new(title: &'a str, mode: Mode<'a>) -> RemoteResult<Self> {
        Self::with_layout(title, mode, false)
    }

    fn with_layout(title: &'a str, mode: Mode<'a>, hub: bool) -> RemoteResult<Self> {
        validate_line(title)?;
        let message = match &mode {
            Mode::Confirm(message, ..)
            | Mode::Notice(message)
            | Mode::Waiting(message)
            | Mode::Input { message, .. } => *message,
            _ => "",
        };
        if message.len() > 24 * 1024 {
            return Err(invalid("Remote prompt exceeds 24 KiB").into());
        }
        let (conn, screen_index) = xbar_core::x11_connection::connect(None)?;
        let screen = &conn.setup().roots[screen_index];
        let monitor = placement_monitor(
            &conn,
            screen.root,
            screen.width_in_pixels,
            screen.height_in_pixels,
        );
        if monitor.2 < 320 || monitor.3 < 240 {
            return Err(invalid("remote surface needs at least a 320×240 display").into());
        }
        let width = usize::from(monitor.2)
            .saturating_sub(48)
            .clamp(
                320,
                if matches!(mode, Mode::Phone) {
                    760
                } else {
                    1040
                },
            )
            .min(usize::from(monitor.2));
        let message_lines = wrap_message(message, width - PAD * 2);
        let preferred_height = match mode {
            Mode::Phone => 424,
            Mode::Choose(rows) => hub::preferred_list_height(rows.len(), hub),
            Mode::Input { .. } => (280 + message_lines.len().min(12) * 25).clamp(330, 600),
            Mode::Confirm(..) | Mode::Notice(_) | Mode::Waiting(_) => {
                (200 + message_lines.len().min(16) * 25).clamp(300, 690)
            }
        };
        let height = usize::from(monitor.3)
            .saturating_sub(64)
            .clamp(240, preferred_height)
            .min(usize::from(monitor.3));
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
        let acquire = !matches!(mode, Mode::Phone | Mode::Waiting(_));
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
        if !matches!(mode, Mode::Phone) {
            conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
                .check()?;
        }
        // The launcher handoff is complete. An open picker must not reserve
        // the keyboard against JWM's lock shortcut or idle lock. Only a
        // password prompt needs exclusive input to prevent accidental typing
        // into another application.
        if acquire && !matches!(mode, Mode::Input { secret: true, .. }) {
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
        let config = Config::load_from_file(Config::resolve_load_path()).unwrap_or_default();
        let palette = ShellPalette::for_dark(!matches!(config.ui_theme(), "glass" | "paper"));
        // Reserve the full admitted input so typing never reallocates a secret.
        let mut typed = Zeroizing::new(String::with_capacity(MAX_INPUT));
        if let Mode::Input { initial, .. } = &mode {
            typed.push_str(initial);
        }
        let matches = match &mode {
            Mode::Choose(rows) => (0..rows.len()).collect(),
            _ => Vec::new(),
        };
        Ok(Self {
            conn,
            window,
            focus_handoff: (acquire && !matches!(mode, Mode::Input { secret: true, .. }))
                .then(|| (root, Instant::now())),
            gc,
            wm_delete,
            monitor,
            width,
            height,
            depth,
            masks,
            title,
            mode,
            typed,
            matches,
            selected: 0,
            first: 0,
            accept: false,
            message_lines,
            message_offset: 0,
            mapping: keyboard.keysyms,
            keysyms_per_keycode: usize::from(keyboard.keysyms_per_keycode),
            min_keycode,
            num_lock_mask,
            level_three_mask,
            font: config.system_ui_font().to_owned(),
            palette,
            quality_error: None,
            shortcuts: Vec::new(),
            pressed: None,
            hover: None,
            hub: None,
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

    fn filter(&mut self) {
        if let Mode::Choose(rows) = self.mode {
            if self.hub.is_some() {
                self.filter_hub(false);
                return;
            }
            self.pressed = None;
            self.hover = None;
            let query = self.typed.to_lowercase();
            self.matches = rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    let matched = query.is_empty() || row.to_lowercase().contains(&query);
                    matched.then_some(index)
                })
                .collect();
            self.selected = 0;
            self.first = 0;
        }
    }
    fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            return;
        }
        self.selected = if self.selected >= self.matches.len() {
            // After the selected computer leaves the filtered list, resume
            // at the first row for Down and at the last row for Up.
            if delta < 0 { self.matches.len() - 1 } else { 0 }
        } else {
            self.selected
                .saturating_add_signed(delta)
                .min(self.matches.len() - 1)
        };
        if self.selected < self.first {
            self.first = self.selected;
        }
        if self.selected >= self.first + self.visible() {
            self.first = self.selected + 1 - self.visible();
        }
    }
    fn shortcut_buttons(&self) -> impl Iterator<Item = (usize, &'static str, usize)> + '_ {
        // Keep Setup and Phone visible on laptop screens. Hidden shortcuts
        // stay available by keyboard and in Tools.
        let visible = if self.height < 355 {
            0
        } else {
            self.width.saturating_sub(PAD + 236 - 8) / 156
        };
        let first = self.shortcuts.len().saturating_sub(visible);
        self.shortcuts[first..]
            .iter()
            .enumerate()
            .map(|(i, &(index, _, label))| {
                let left = self.width - (PAD + 148 + i * 156);
                (index, label, left)
            })
    }

    fn accept_answer(&mut self) -> Answer {
        if matches!(self.mode, Mode::Input { .. }) {
            Answer::Text(std::mem::take(&mut self.typed))
        } else {
            Answer::Confirmed
        }
    }

    fn run(&mut self, qualities: &[StreamQuality]) -> RemoteResult<Answer> {
        self.run_until(qualities, || false)
    }

    fn run_until(
        &mut self,
        qualities: &[StreamQuality],
        mut stop: impl FnMut() -> bool,
    ) -> RemoteResult<Answer> {
        self.draw(qualities)?;
        loop {
            if stop() {
                return Ok(Answer::Cancelled);
            }
            let Some(event) = self.next_event(qualities)? else {
                continue;
            };
            match event {
                Event::Expose(event) if event.count == 0 => self.draw(qualities)?,
                Event::ClientMessage(event) if event.data.as_data32()[0] == self.wm_delete => {
                    return Ok(Answer::Cancelled);
                }
                Event::DestroyNotify(_) => return Ok(Answer::Cancelled),
                Event::FocusOut(event) => {
                    // A grab can temporarily take focus, e.g. for the lock
                    // screen. Never retain a pending click or a positive
                    // confirmation across it. Another window taking normal
                    // focus dismisses the top-level, override-redirect menu.
                    let changed = self.pressed.is_some() || self.hover.is_some() || self.accept;
                    self.pressed = None;
                    self.hover = None;
                    self.accept = false;
                    let lost_focus =
                        event.mode == NotifyMode::NORMAL && !self.keep_dialog_focus()?;
                    if let Some(hub) = &mut self.hub {
                        hub.last_click = None;
                        if lost_focus {
                            return Ok(Answer::Cancelled);
                        }
                    }
                    if changed {
                        self.draw(qualities)?;
                    }
                }
                Event::MotionNotify(event) => {
                    let hover = self.hit(event.event_x, event.event_y);
                    if hover != self.hover {
                        self.hover = hover;
                        self.draw(qualities)?;
                    }
                }
                Event::LeaveNotify(_) if self.hover.take().is_some() => self.draw(qualities)?,
                Event::ButtonRelease(event) if event.detail == 1 => {
                    if let Some(hit) = self.pressed.take() {
                        if self.hit(event.event_x, event.event_y) == Some(hit)
                            && let Some(answer) =
                                self.release(hit, event.time, event.event_x, event.event_y)
                        {
                            return Ok(answer);
                        }
                        self.draw(qualities)?;
                    }
                }
                Event::ButtonPress(event) => {
                    self.pressed = None;
                    if event.detail == 1 && self.hub.is_none() {
                        self.conn
                            .set_input_focus(InputFocus::PARENT, self.window, event.time)?;
                    }
                    match event.detail {
                        4 if matches!(self.mode, Mode::Choose(_)) => self.move_selection(-1),
                        5 if matches!(self.mode, Mode::Choose(_)) => self.move_selection(1),
                        4 => self.scroll_message(-1),
                        5 => self.scroll_message(1),
                        1 => self.pressed = self.hit(event.event_x, event.event_y),
                        _ => continue,
                    }
                    self.draw(qualities)?;
                }
                Event::KeyPress(event) => {
                    if let Some(hub) = &mut self.hub {
                        hub.last_click = None;
                    }
                    self.quality_error = None;
                    self.pressed = None;
                    self.hover = None;
                    // A launcher may release its grab before Alt/Super is
                    // up. Never turn a remaining WM chord into a local
                    // Return, Tab or shortcut, including on confirmations.
                    if event.state.intersects(KeyButMask::MOD1 | KeyButMask::MOD4) {
                        continue;
                    }
                    let code = usize::from(event.detail.saturating_sub(self.min_keycode));
                    let offset = code * self.keysyms_per_keycode;
                    let shift = event.state.contains(KeyButMask::SHIFT);
                    let mods = u16::from(event.state);
                    let group =
                        if mods & self.level_three_mask != 0 && self.keysyms_per_keycode >= 4 {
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
                    if event.state.contains(KeyButMask::CONTROL)
                        && base == u32::from(b'u')
                        && (matches!(self.mode, Mode::Choose(_))
                            || matches!(self.mode, Mode::Input { secret: false, .. }))
                    {
                        self.typed.clear();
                        self.filter();
                        self.draw(qualities)?;
                        continue;
                    }
                    if event.state.contains(KeyButMask::CONTROL)
                        && let Some(&(index, _, _)) = self
                            .shortcuts
                            .iter()
                            .find(|(_, key, _)| base == u32::from(*key))
                    {
                        return Ok(Answer::Choice(index));
                    }
                    let accepts_text = matches!(self.mode, Mode::Choose(_) | Mode::Input { .. })
                        && !event.state.contains(KeyButMask::CONTROL);
                    match symbol {
                        0xff1b if self.hub.is_some() && !self.typed.is_empty() => {
                            self.activate(Hit::Clear);
                        }
                        0xff1b => return Ok(Answer::Cancelled),
                        0xffbe if self.hub.is_some() => return Ok(Answer::Guide),
                        0xffc2 if self.hub.is_some() => {
                            self.activate(Hit::Check);
                        }
                        0xffbf if self.hub.is_some() => {
                            if let Some(index) = self.selected_saved() {
                                return Ok(Answer::Options(index));
                            }
                        }
                        0xffc0 | 0xffc1 if self.hub.is_some() => {
                            if let Some(index) = self.selected_saved() {
                                let preset = if symbol == 0xffc0 {
                                    CopyPreset::FromHost
                                } else {
                                    CopyPreset::BothWays
                                };
                                return Ok(Answer::Copies(index, preset));
                            }
                        }
                        0xff09 | 0xfe20 if self.hub.is_some() => self.next_group(shift),
                        0xff0d | 0xff8d
                            if self.hub.is_some() && event.state.contains(KeyButMask::CONTROL) =>
                        {
                            if let Some(index) = self.selected_saved() {
                                return Ok(Answer::View(index));
                            }
                        }
                        0xff0d | 0xff8d => match self.mode {
                            Mode::Phone | Mode::Waiting(_) => {}
                            Mode::Choose(_) => {
                                if let Some(choice) = self.matches.get(self.selected) {
                                    return Ok(Answer::Choice(*choice));
                                }
                            }
                            Mode::Confirm(..) if !self.accept => return Ok(Answer::Cancelled),
                            _ => return Ok(self.accept_answer()),
                        },
                        0xff51 | 0xff53 if !qualities.is_empty() => {
                            if let Some(&index) = self.matches.get(self.selected)
                                && index < qualities.len()
                            {
                                return Ok(Answer::Quality(
                                    index,
                                    if symbol == 0xff51 { -1 } else { 1 },
                                ));
                            }
                        }
                        0xff52 if matches!(self.mode, Mode::Choose(_)) => self.move_selection(-1),
                        0xff54 if matches!(self.mode, Mode::Choose(_)) => self.move_selection(1),
                        0xff52 => self.scroll_message(-1),
                        0xff54 => self.scroll_message(1),
                        0xff55 if matches!(self.mode, Mode::Choose(_)) => {
                            self.move_selection(-(self.visible() as isize))
                        }
                        0xff56 if matches!(self.mode, Mode::Choose(_)) => {
                            self.move_selection(self.visible() as isize)
                        }
                        0xff55 => self.scroll_message(-(self.message_layout().2 as isize)),
                        0xff56 => self.scroll_message(self.message_layout().2 as isize),
                        0xff50 if matches!(self.mode, Mode::Choose(_)) => {
                            self.selected = 0;
                            self.move_selection(0);
                        }
                        0xff57 if matches!(self.mode, Mode::Choose(_)) => {
                            self.selected = self.matches.len().saturating_sub(1);
                            self.move_selection(0);
                        }
                        0xff09 | 0xff51 | 0xff53 if matches!(self.mode, Mode::Confirm(..)) => {
                            self.accept = !self.accept
                        }
                        0xff08 => {
                            pop_secret(&mut self.typed);
                            self.filter();
                        }
                        _ if accepts_text => {
                            let keysym = xkbcommon::xkb::Keysym::new(symbol);
                            let character = xkbcommon::xkb::keysym_to_utf32(keysym);
                            let printable = char::from_u32(character).filter(|ch| !ch.is_control());
                            let fits = |ch: &char| self.typed.len() + ch.len_utf8() <= MAX_INPUT;
                            if let Some(ch) = printable.filter(fits) {
                                self.typed.push(ch);
                                self.filter();
                            }
                        }
                        _ => {}
                    }
                    self.draw(qualities)?;
                }
                _ => {}
            }
        }
    }

    fn draw(&self, qualities: &[StreamQuality]) -> RemoteResult<()> {
        let mut canvas = Canvas::new(self.width, self.height, self.palette.panel, &self.font);
        canvas.rect(0, 0, self.width, 4, self.palette.accent);
        canvas.text(
            if self.hub.is_some() && self.width < 600 {
                12
            } else {
                PAD
            },
            if self.hub.is_some() && self.height < 355 {
                7
            } else {
                23
            },
            self.title,
            25.0,
            self.palette.ink,
            self.width - PAD * 2,
        );
        match self.mode {
            Mode::Phone => return Err(invalid("phone sharing requires the session loop").into()),
            Mode::Choose(_) => self.draw_choices(&mut canvas, qualities),
            Mode::Input { secret, .. } => {
                self.draw_message(&mut canvas);
                let y = self.height - FOOT - 65;
                canvas.rect(PAD, y, self.width - PAD * 2, 46, self.palette.field);
                let shown = if secret {
                    "•".repeat(self.typed.chars().count())
                } else {
                    self.typed.to_string()
                };
                canvas.search_text(
                    PAD + 12,
                    y + 12,
                    &shown,
                    18.0,
                    self.palette.ink,
                    self.width - PAD * 2 - 24,
                );
                self.draw_prompt_actions(&mut canvas);
            }
            Mode::Notice(_) | Mode::Waiting(_) | Mode::Confirm(..) => {
                self.draw_message(&mut canvas);
                self.draw_prompt_actions(&mut canvas);
            }
        }
        canvas.upload(&self.conn, self.window, self.gc, self.depth, self.masks)?;
        self.conn.flush()?;
        Ok(())
    }

    fn message_layout(&self) -> (usize, usize, usize) {
        let y = if self.height < 270 { 62 } else { 82 };
        let field = if matches!(self.mode, Mode::Input { .. }) {
            65
        } else {
            0
        };
        let bottom = self.height - FOOT - field;
        let count = (bottom.saturating_sub(y + 22) / 25).max(1);
        (y, bottom, count)
    }

    fn scroll_message(&mut self, step: isize) {
        self.message_offset = self.message_offset.saturating_add_signed(step).min(
            self.message_lines
                .len()
                .saturating_sub(self.message_layout().2),
        );
    }

    fn draw_message(&self, canvas: &mut Canvas<'_>) {
        let (mut y, bottom, count) = self.message_layout();
        let available = self.width - PAD * 2;
        for line in self
            .message_lines
            .iter()
            .skip(self.message_offset)
            .take(count)
        {
            canvas.text(PAD, y, line, 15.0, self.palette.ink, available);
            y += 25;
        }
        if self.message_lines.len() > count && bottom >= y + 18 {
            canvas.text(
                PAD,
                bottom - 20,
                "PgUp / PgDn or wheel  Scroll",
                12.0,
                self.palette.muted_ink,
                available,
            );
        }
    }
}

// Size the window and scroll the same wrapped lines, including a long path
// or access instructions on the smallest supported monitor.
fn wrap_message(message: &str, width: usize) -> Vec<String> {
    let columns = (width / 9).max(16);
    let mut lines = Vec::new();
    for line in message.lines() {
        let chars: Vec<_> = line.chars().filter(|ch| !ch.is_control()).collect();
        let mut rest = chars.as_slice();
        loop {
            let mut cells = 0;
            let split = rest.iter().position(|ch| {
                cells += if ch.is_ascii() { 1 } else { 2 };
                cells > columns
            });
            let Some(split) = split else {
                lines.push(rest.iter().collect());
                break;
            };
            let end = rest[..split]
                .iter()
                .rposition(|ch| ch.is_whitespace())
                .filter(|&n| n > 0)
                .map_or(split, |n| n + 1);
            lines.push(rest[..end].iter().collect());
            rest = &rest[end..];
        }
    }
    lines
}

impl Drop for Dialog<'_> {
    fn drop(&mut self) {
        self.typed.zeroize();
        if matches!(self.mode, Mode::Input { secret: true, .. }) {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.flush();
    }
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

fn pop_secret(value: &mut String) {
    if let Some(character) = value.pop() {
        let len = value.len();
        // SAFETY: only the spare bytes left by the removed character are wiped.
        unsafe {
            value
                .as_mut_vec()
                .as_mut_ptr()
                .add(len)
                .write_bytes(0, character.len_utf8())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_instructions_preserve_unicode_and_unbroken_names() {
        let line = "共享此电脑的连接权限。更多设置请打开菜单";
        let path = "/home/user/.config/jwm/remote/hosts/desktop.key";
        let lines = wrap_message(&format!("{line}\n\n{path}"), 264);
        assert_eq!(lines[2], "");
        assert_eq!(lines.concat(), format!("{line}{path}"));
        assert!(lines.iter().all(|l| l.chars().count() <= 29));
    }

    #[test]
    fn dialog_rows_and_text_are_bounded() {
        assert!(validate_line("192.0.2.10 · recently connected").is_ok());
        assert!(validate_line("host\nCancel").is_err());
        assert!(validate_line(&"x".repeat(MAX_INPUT + 1)).is_err());
        let mut value = String::from("a密");
        pop_secret(&mut value);
        assert_eq!(value, "a");
    }
}
