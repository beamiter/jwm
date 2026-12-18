//! JWM's native Remote Control surface and OpenSSH prompts.

use clap::ValueEnum as _;
use jwm::backend::compositor_font::render_ui_text_to_rgba;
use jwm::config::Config;
use jwm::remote::RemoteResult;
use jwm::remote::quality::StreamQuality;
use std::io;
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, GrabMode, GrabStatus,
    InputFocus, KeyButMask, PropMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use xbar_core::components::Interaction;
use xbar_core::shell_palette::ShellPalette;
use zeroize::{Zeroize, Zeroizing};

const PAD: usize = 28;
const ROW: usize = 62;
const TOP: usize = 132;
const FOOT: usize = 62;
const MAX_INPUT: usize = 2048;

pub fn choose(title: &str, rows: &[String]) -> RemoteResult<Option<usize>> {
    choose_at(title, rows, 0)
}

pub fn choose_at(title: &str, rows: &[String], selected: usize) -> RemoteResult<Option<usize>> {
    if rows.is_empty() {
        return Ok(None);
    }
    let mut dialog = choices(title, rows, selected)?;
    match dialog.run(&[])? {
        Answer::Choice(index) => Ok(Some(index)),
        _ => Ok(None),
    }
}

fn choices<'a>(title: &'a str, rows: &'a [String], selected: usize) -> RemoteResult<Dialog<'a>> {
    if rows.len() > 520 {
        return Err(invalid("at most 520 remote choices are supported").into());
    }
    for row in rows {
        validate_line(row)?;
    }
    let mut dialog = Dialog::new(title, Mode::Choose(rows))?;
    dialog.move_selection(selected as isize);
    Ok(dialog)
}

/// The first rows are computers. Quality controls edit those rows in-place,
/// retaining the current filter, scroll position and keyboard focus.
pub fn choose_computer(
    rows: &[String],
    qualities: &mut [StreamQuality],
    restore: usize,
    backup: Option<usize>,
    mut save: impl FnMut(usize, StreamQuality) -> RemoteResult<()>,
) -> RemoteResult<Option<usize>> {
    let mut dialog = choices("Remote Control", rows, 0)?;
    dialog.shortcuts.push((restore, b'r', "Restore   Ctrl+R"));
    if let Some(backup) = backup {
        dialog.shortcuts.push((backup, b'b', "Back up   Ctrl+B"));
    }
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
            Answer::Choice(index) => return Ok(Some(index)),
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
    Ok(matches!(
        Dialog::new(title, Mode::Confirm(message, action))?.run(&[])?,
        Answer::Confirmed
    ))
}

pub fn notice(title: &str, message: &str) -> RemoteResult<()> {
    Dialog::new(title, Mode::Notice(message))?.run(&[])?;
    Ok(())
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
    Confirm(&'a str, &'a str),
    Notice(&'a str),
}
enum Answer {
    Cancelled,
    Choice(usize),
    Quality(usize, isize),
    Text(Zeroizing<String>),
    Confirmed,
}

struct Dialog<'a> {
    conn: RustConnection,
    window: u32,
    gc: u32,
    wm_delete: u32,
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
    message_offset: usize,
    mapping: Vec<u32>,
    keysyms_per_keycode: usize,
    min_keycode: u8,
    num_lock_mask: u16,
    level_three_mask: u16,
    font: String,
    palette: ShellPalette,
    keyboard_grab: bool,
    quality_error: Option<String>,
    // Pinned actions target the same searchable rows as keyboard navigation.
    shortcuts: Vec<(usize, u8, &'static str)>,
    pressed: Option<usize>,
}

impl<'a> Dialog<'a> {
    fn new(title: &'a str, mode: Mode<'a>) -> RemoteResult<Self> {
        validate_line(title)?;
        let message = match &mode {
            Mode::Confirm(message, _) | Mode::Notice(message) | Mode::Input { message, .. } => {
                *message
            }
            _ => "",
        };
        if message.len() > 24 * 1024 {
            return Err(invalid("Remote prompt exceeds 24 KiB").into());
        }
        let (conn, screen_index) = x11rb::connect(None)?;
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
            .clamp(320, 1040)
            .min(usize::from(monitor.2));
        let preferred_height = match mode {
            Mode::Choose(_) => 690,
            Mode::Input { message, .. } => {
                (280 + message.lines().count().min(12) * 25).clamp(330, 600)
            }
            Mode::Confirm(message, _) | Mode::Notice(message) => {
                (200 + message.lines().count().min(16) * 25).clamp(300, 690)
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
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        )?
        .check()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?.check()?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )?;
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
        conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
            .check()?;
        let keyboard_grab = conn
            .grab_keyboard(
                false,
                window,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?
            .status
            == GrabStatus::SUCCESS;
        if !keyboard_grab {
            return Err(io::Error::other("remote surface could not acquire the keyboard").into());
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
            gc,
            wm_delete,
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
            message_offset: 0,
            mapping: keyboard.keysyms,
            keysyms_per_keycode: usize::from(keyboard.keysyms_per_keycode),
            min_keycode,
            num_lock_mask,
            level_three_mask,
            font: config.system_ui_font().to_owned(),
            palette,
            keyboard_grab,
            quality_error: None,
            shortcuts: Vec::new(),
            pressed: None,
        })
    }

    fn visible(&self) -> usize {
        ((self.height - TOP - FOOT) / ROW).max(1)
    }
    fn filter(&mut self) {
        if let Mode::Choose(rows) = self.mode {
            let query = self.typed.to_lowercase();
            self.matches = rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| row.to_lowercase().contains(&query).then_some(index))
                .collect();
            self.selected = 0;
            self.first = 0;
        }
    }
    fn move_selection(&mut self, delta: isize) {
        if self.matches.is_empty() {
            return;
        }
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(self.matches.len() - 1);
        if self.selected < self.first {
            self.first = self.selected;
        }
        if self.selected >= self.first + self.visible() {
            self.first = self.selected + 1 - self.visible();
        }
    }
    fn shortcut_buttons(&self) -> impl Iterator<Item = (usize, &'static str, usize)> + '_ {
        self.shortcuts
            .iter()
            .enumerate()
            .filter_map(|(i, &(index, _, label))| {
                let left = self.width.checked_sub(PAD + 148 + i * 156)?;
                (left >= 246).then_some((index, label, left))
            })
    }

    fn shortcut_at(&self, x: i16, y: i16) -> Option<usize> {
        let x = usize::try_from(x).ok()?;
        self.shortcut_buttons().find_map(|(index, _, left)| {
            ((16..56).contains(&y) && (left..left + 148).contains(&x)).then_some(index)
        })
    }

    fn run(&mut self, qualities: &[StreamQuality]) -> RemoteResult<Answer> {
        self.draw(qualities)?;
        loop {
            let event = self.conn.wait_for_event()?;
            match event {
                Event::Expose(event) if event.count == 0 => self.draw(qualities)?,
                Event::ClientMessage(event) if event.data.as_data32()[0] == self.wm_delete => {
                    return Ok(Answer::Cancelled);
                }
                Event::DestroyNotify(_) => return Ok(Answer::Cancelled),
                Event::ButtonRelease(event) if event.detail == 1 => {
                    if let Some(index) = self.pressed.take() {
                        if self.shortcut_at(event.event_x, event.event_y) == Some(index) {
                            return Ok(Answer::Choice(index));
                        }
                        self.draw(qualities)?;
                    }
                }
                Event::ButtonPress(event) => {
                    if event.detail == 1 {
                        self.pressed = self.shortcut_at(event.event_x, event.event_y);
                    }
                    let y = usize::try_from(event.event_y).unwrap_or(0);
                    if matches!(self.mode, Mode::Choose(_)) {
                        match event.detail {
                            4 => self.move_selection(-1),
                            5 => self.move_selection(1),
                            1 if y >= TOP && y < self.height - FOOT => {
                                let visible = (y - TOP) / ROW;
                                if visible >= self.visible() {
                                    continue;
                                }
                                let index = self.first + visible;
                                if let Some(&choice) = self.matches.get(index) {
                                    let x = usize::try_from(event.event_x).unwrap_or(0);
                                    let (left, right) = self.quality_bounds();
                                    if choice < qualities.len() && (left..right).contains(&x) {
                                        if !(8..ROW - 14).contains(&((y - TOP) % ROW)) {
                                            continue;
                                        }
                                        self.selected = index;
                                        let step = if x < (left + right) / 2 { -1 } else { 1 };
                                        return Ok(Answer::Quality(choice, step));
                                    }
                                    return Ok(Answer::Choice(choice));
                                }
                            }
                            _ => {}
                        }
                    } else if event.detail == 1 && y >= self.height - FOOT {
                        if matches!(self.mode, Mode::Notice(_)) {
                            return Ok(Answer::Confirmed);
                        }
                        if usize::try_from(event.event_x).unwrap_or(0) < self.width / 2 {
                            return Ok(Answer::Cancelled);
                        }
                        if matches!(self.mode, Mode::Confirm(..)) {
                            return Ok(Answer::Confirmed);
                        }
                        return Ok(Answer::Text(std::mem::replace(
                            &mut self.typed,
                            Zeroizing::new(String::new()),
                        )));
                    }
                    self.draw(qualities)?;
                }
                Event::KeyPress(event) => {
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
                        && !event.state.intersects(KeyButMask::MOD1 | KeyButMask::MOD4)
                        && let Some(&(index, _, _)) = self
                            .shortcuts
                            .iter()
                            .find(|(_, key, _)| base == u32::from(*key))
                    {
                        return Ok(Answer::Choice(index));
                    }
                    let shortcuts = KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
                    let accepts_text = !matches!(self.mode, Mode::Confirm(..) | Mode::Notice(_))
                        && !event.state.intersects(shortcuts);
                    match symbol {
                        0xff1b => return Ok(Answer::Cancelled),
                        0xff0d | 0xff8d => match self.mode {
                            Mode::Choose(_) => {
                                if let Some(choice) = self.matches.get(self.selected) {
                                    return Ok(Answer::Choice(*choice));
                                }
                            }
                            Mode::Notice(_) => return Ok(Answer::Confirmed),
                            Mode::Confirm(..) if self.accept => return Ok(Answer::Confirmed),
                            Mode::Confirm(..) => return Ok(Answer::Cancelled),
                            Mode::Input { .. } => {
                                return Ok(Answer::Text(std::mem::replace(
                                    &mut self.typed,
                                    Zeroizing::new(String::new()),
                                )));
                            }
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
                        0xff52 => self.move_selection(-1),
                        0xff54 => self.move_selection(1),
                        0xff55 if matches!(self.mode, Mode::Choose(_)) => {
                            self.move_selection(-(self.visible() as isize))
                        }
                        0xff56 if matches!(self.mode, Mode::Choose(_)) => {
                            self.move_selection(self.visible() as isize)
                        }
                        0xff55 => {
                            self.message_offset =
                                self.message_offset.saturating_sub(self.message_layout().2)
                        }
                        0xff56 => {
                            self.message_offset =
                                self.message_offset.saturating_add(self.message_layout().2)
                        }
                        0xff50 if matches!(self.mode, Mode::Choose(_)) => {
                            self.move_selection(-(self.matches.len() as isize))
                        }
                        0xff57 if matches!(self.mode, Mode::Choose(_)) => {
                            self.move_selection(self.matches.len() as isize)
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

    fn quality_bounds(&self) -> (usize, usize) {
        let right = self.width - PAD;
        (right - (self.width / 3).min(190), right)
    }

    fn draw(&self, qualities: &[StreamQuality]) -> RemoteResult<()> {
        let mut canvas = Canvas::new(self.width, self.height, self.palette.panel, &self.font);
        canvas.rect(0, 0, self.width, 4, self.palette.accent);
        canvas.text(
            PAD,
            23,
            self.title,
            25.0,
            self.palette.ink,
            self.width - PAD * 2,
        );
        match self.mode {
            Mode::Choose(rows) => {
                for (index, label, left) in self.shortcut_buttons() {
                    let style = self.palette.button(
                        false,
                        Interaction::resolve(true, false, self.pressed == Some(index)),
                    );
                    canvas.rect(left, 16, 148, 40, style.rim);
                    canvas.rect(
                        left + 1,
                        17,
                        146,
                        38,
                        style.wash.unwrap_or(self.palette.field),
                    );
                    canvas.text(left + 12, 27, label, 15.0, style.ink, 132);
                }
                canvas.rect(PAD, 76, self.width - PAD * 2, 40, self.palette.field);
                let query = if self.typed.is_empty() {
                    "Search"
                } else {
                    &self.typed
                };
                canvas.text(
                    PAD + 12,
                    85,
                    query,
                    16.0,
                    self.palette.muted_ink,
                    self.width - PAD * 2 - 24,
                );
                let (left, right) = self.quality_bounds();
                if !qualities.is_empty() {
                    canvas.text(
                        left + 6,
                        TOP - 16,
                        "Image quality",
                        12.0,
                        self.palette.muted_ink,
                        right - left,
                    );
                }
                for (visible, index) in self
                    .matches
                    .iter()
                    .skip(self.first)
                    .take(self.visible())
                    .enumerate()
                {
                    let y = TOP + visible * ROW;
                    let selected = self.first + visible == self.selected;
                    if selected {
                        canvas.rect(
                            PAD - 7,
                            y,
                            self.width - PAD * 2 + 14,
                            ROW - 6,
                            self.palette.selection,
                        );
                    }
                    let ink = if selected {
                        [1.0, 1.0, 1.0, 1.0]
                    } else {
                        self.palette.ink
                    };
                    let row_right = if let Some(quality) = qualities.get(*index) {
                        let label = match quality {
                            StreamQuality::Auto => "Auto",
                            StreamQuality::Economy => "720p",
                            StreamQuality::Balanced => "1080p",
                            StreamQuality::High => "1440p",
                            StreamQuality::Native => "Native",
                        };
                        canvas.rect(left, y + 8, right - left, ROW - 22, self.palette.field);
                        canvas.text(left + 6, y + 17, "‹", 18.0, self.palette.ink, 14);
                        canvas.text(
                            left + 25,
                            y + 18,
                            label,
                            15.0,
                            self.palette.ink,
                            right - left - 42,
                        );
                        canvas.text(right - 15, y + 17, "›", 18.0, self.palette.ink, 14);
                        left
                    } else {
                        self.width - PAD
                    };
                    let mut fields = rows[*index].split("  |  ");
                    canvas.text(
                        PAD + 8,
                        y + 7,
                        fields.next().unwrap_or_default(),
                        17.0,
                        ink,
                        row_right - PAD - 16,
                    );
                    let detail = fields.collect::<Vec<_>>().join(" · ");
                    if !detail.is_empty() {
                        canvas.text(PAD + 8, y + 31, &detail, 13.0, ink, row_right - PAD - 16);
                    }
                }
                if self.matches.is_empty() {
                    canvas.text(
                        PAD,
                        TOP + 24,
                        "No matches",
                        16.0,
                        self.palette.muted_ink,
                        self.width - PAD * 2,
                    );
                }
                canvas.text(
                    PAD,
                    self.height - 36,
                    self.quality_error
                        .as_deref()
                        .unwrap_or(if qualities.is_empty() {
                            "↑ ↓  Navigate    Enter  Select    Esc  Close"
                        } else {
                            "← →  Quality    Enter  Open    Esc  Close"
                        }),
                    13.0,
                    self.palette.muted_ink,
                    self.width - PAD * 2,
                );
            }
            Mode::Input {
                message, secret, ..
            } => {
                self.draw_message(&mut canvas, message);
                let y = self.height - FOOT - 65;
                canvas.rect(PAD, y, self.width - PAD * 2, 46, self.palette.field);
                let shown = if secret {
                    "•".repeat(self.typed.chars().count())
                } else {
                    self.typed.to_string()
                };
                canvas.text(
                    PAD + 12,
                    y + 12,
                    &shown,
                    18.0,
                    self.palette.ink,
                    self.width - PAD * 2 - 24,
                );
                canvas.text(
                    PAD,
                    self.height - 36,
                    "Esc  Cancel",
                    15.0,
                    self.palette.muted_ink,
                    self.width / 2 - PAD,
                );
                canvas.text(
                    self.width / 2 + 16,
                    self.height - 36,
                    "Enter  Continue",
                    15.0,
                    self.palette.accent,
                    self.width / 2 - PAD,
                );
            }
            Mode::Notice(message) => {
                self.draw_message(&mut canvas, message);
                canvas.rect(
                    PAD,
                    self.height - FOOT + 4,
                    self.width - PAD * 2,
                    38,
                    self.palette.selection,
                );
                canvas.text(
                    PAD + 12,
                    self.height - FOOT + 14,
                    "Enter  Done",
                    16.0,
                    [1.0; 4],
                    self.width - PAD * 2 - 24,
                );
            }
            Mode::Confirm(message, action) => {
                self.draw_message(&mut canvas, message);
                let left = if self.accept {
                    self.palette.field
                } else {
                    self.palette.selection
                };
                let right = if self.accept {
                    self.palette.selection
                } else {
                    self.palette.field
                };
                canvas.rect(
                    PAD,
                    self.height - FOOT + 4,
                    self.width / 2 - PAD - 8,
                    38,
                    left,
                );
                canvas.rect(
                    self.width / 2 + 8,
                    self.height - FOOT + 4,
                    self.width / 2 - PAD - 8,
                    38,
                    right,
                );
                canvas.text(
                    PAD + 12,
                    self.height - FOOT + 14,
                    "Cancel",
                    16.0,
                    if self.accept {
                        self.palette.ink
                    } else {
                        [1.0; 4]
                    },
                    self.width / 2 - PAD - 32,
                );
                canvas.text(
                    self.width / 2 + 20,
                    self.height - FOOT + 14,
                    action,
                    16.0,
                    if self.accept {
                        [1.0; 4]
                    } else {
                        self.palette.ink
                    },
                    self.width / 2 - PAD - 32,
                );
            }
        }
        let mut image = Image::allocate_native(
            self.width as u16,
            self.height as u16,
            self.depth,
            self.conn.setup(),
        )?;
        let (pixels, _) = canvas.pixels.as_chunks::<3>();
        for (index, pixel) in pixels.iter().enumerate() {
            let color = self
                .masks
                .iter()
                .zip(pixel)
                .fold(0, |color, (mask, channel)| {
                    let shift = mask.trailing_zeros();
                    let max = mask >> shift;
                    color | ((u32::from(*channel) * max / 255) << shift)
                });
            image.put_pixel(
                (index % self.width) as u16,
                (index / self.width) as u16,
                color,
            );
        }
        for cookie in image.put(&self.conn, self.window, self.gc, 0, 0)? {
            cookie.check()?;
        }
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

    fn draw_message(&self, canvas: &mut Canvas<'_>, message: &str) {
        let (mut y, bottom, count) = self.message_layout();
        let available = self.width - PAD * 2;
        let max_chars = (available / 9).max(16);
        let lines: Vec<String> = message
            .lines()
            .flat_map(|line| {
                let chars: Vec<_> = line.chars().filter(|ch| !ch.is_control()).collect();
                if chars.is_empty() {
                    return vec![String::new()];
                }
                let mut lines = Vec::new();
                let mut rest = chars.as_slice();
                while rest.len() > max_chars {
                    let end = rest[..max_chars]
                        .iter()
                        .rposition(|ch| ch.is_whitespace())
                        .filter(|&n| n > 0)
                        .map_or(max_chars, |n| n + 1);
                    lines.push(rest[..end].iter().collect());
                    rest = &rest[end..];
                }
                lines.push(rest.iter().collect());
                lines
            })
            .collect();
        let offset = self.message_offset.min(lines.len().saturating_sub(count));
        for line in lines.iter().skip(offset).take(count) {
            canvas.text(PAD, y, line, 15.0, self.palette.ink, available);
            y += 25;
        }
        if lines.len() > count && bottom >= y + 18 {
            canvas.text(
                PAD,
                bottom - 20,
                "Page Up / Page Down  Scroll message",
                12.0,
                self.palette.muted_ink,
                available,
            );
        }
    }
}

impl Drop for Dialog<'_> {
    fn drop(&mut self) {
        self.typed.zeroize();
        if self.keyboard_grab {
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

struct Canvas<'a> {
    pixels: Vec<u8>,
    width: usize,
    height: usize,
    font: &'a str,
}
impl<'a> Canvas<'a> {
    fn new(width: usize, height: usize, color: [f32; 4], font: &'a str) -> Self {
        let rgb = ShellPalette::ink8(color);
        Self {
            pixels: [rgb[0], rgb[1], rgb[2]].repeat(width * height),
            width,
            height,
            font,
        }
    }
    fn rect(&mut self, x: usize, y: usize, width: usize, height: usize, color: [f32; 4]) {
        let rgb = ShellPalette::ink8(color);
        for row in y..(y + height).min(self.height) {
            for column in x..(x + width).min(self.width) {
                self.pixels[(row * self.width + column) * 3..][..3].copy_from_slice(&rgb[..3]);
            }
        }
    }
    fn text(
        &mut self,
        x: usize,
        y: usize,
        text: &str,
        size: f32,
        color: [f32; 4],
        max_width: usize,
    ) {
        let (pixels, width, height) =
            render_ui_text_to_rgba(text, self.font, size, ShellPalette::ink8(color));
        let width = width as usize;
        for row in 0..(height as usize).min(self.height.saturating_sub(y)) {
            for column in 0..width.min(max_width).min(self.width.saturating_sub(x)) {
                let source = &pixels[(row * width + column) * 4..][..4];
                let target = &mut self.pixels[((y + row) * self.width + x + column) * 3..][..3];
                for channel in 0..3 {
                    target[channel] = ((u32::from(source[channel]) * u32::from(source[3])
                        + u32::from(target[channel]) * (255 - u32::from(source[3])))
                        / 255) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
