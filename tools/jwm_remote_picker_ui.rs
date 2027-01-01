//! JWM's native Remote Control surface and OpenSSH prompts.

use clap::ValueEnum as _;
use jwm::config::Config;
use jwm::remote::RemoteResult;
use jwm::remote::canvas::{self, Canvas, Event, MAX_DIALOG_EVENTS, Role};
use jwm::remote::quality::StreamQuality;
use jwm::remote::usability::ClientStage;
use std::io;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};
use xbar_core::components::Interaction;
use xbar_core::shell_palette::ShellPalette;
use zeroize::Zeroizing;

#[path = "jwm_remote_phone_window.rs"]
mod phone_window;
pub use phone_window::{PhoneCode, PhoneWindow};

#[path = "jwm_remote_hub.rs"]
mod hub;
use crate::access_ui::CopyPreset;
use crate::checks::Computer;
use hub::{Devices, Hit, Hub};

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

/// Copy for choice, confirmation and notice dialogs. Selection, hit testing and
/// shortcuts always use stable row indices, independent of the labels.
pub(crate) struct DialogLabels {
    search: &'static [&'static str],
    no_matches: &'static str,
    navigation: &'static str,
    scroll: &'static str,
    done: &'static str,
}

pub(crate) const DEFAULT_LABELS: DialogLabels = DialogLabels {
    search: &["Search"],
    no_matches: "No matches",
    navigation: "↑ ↓  Navigate    Enter  Select    Esc  Close",
    scroll: "PgUp / PgDn or wheel  Scroll",
    done: "Enter  Done",
};

pub(crate) const ZH_CN: DialogLabels = DialogLabels {
    search: &["搜索选项", "搜索"],
    no_matches: "没有匹配的选项",
    navigation: "↑ ↓  移动    Enter  选择    Esc  关闭",
    scroll: "PgUp / PgDn 或滚轮翻页",
    done: "Enter  完成",
};

impl DialogLabels {
    pub(crate) fn choose(
        &'static self,
        title: &str,
        rows: &[String],
    ) -> RemoteResult<Option<usize>> {
        if rows.is_empty() {
            return Ok(None);
        }
        let mut dialog = choices(title, rows, 0, false)?;
        dialog.labels = self;
        dialog.run_choice()
    }

    pub(crate) fn notice(&'static self, title: &str, message: &str) -> RemoteResult<()> {
        let mut dialog = Dialog::new(title, Mode::Notice(message))?;
        dialog.labels = self;
        dialog.run(&[])?;
        Ok(())
    }

    pub(crate) fn confirm_choice(
        &'static self,
        title: &str,
        message: &str,
        back: &str,
        action: &str,
    ) -> RemoteResult<bool> {
        let mut dialog = Dialog::new(title, Mode::Confirm(message, back, action))?;
        dialog.labels = self;
        Ok(matches!(dialog.run(&[])?, Answer::Confirmed))
    }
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
    dialog.run_choice()
}

/// The category boundaries come from the lists themselves. Display names
/// and localized row labels must never determine which device is opened.
pub fn choose_device(
    rows: &[String],
    starts: [usize; 3],
    shortcuts: Vec<(usize, u8, &'static str)>,
) -> RemoteResult<Option<usize>> {
    let mut dialog = choices("Devices", rows, 0, true)?;
    dialog.devices = Some(Devices::new(starts, rows.len()));
    dialog.shortcuts = shortcuts;
    dialog.run_choice()
}

fn choices<'a>(
    title: &'a str,
    rows: &'a [String],
    selected: usize,
    grouped: bool,
) -> RemoteResult<Dialog<'a>> {
    if rows.len() > 520 {
        return Err(invalid("at most 520 remote choices are supported").into());
    }
    for row in rows {
        validate_line(row)?;
    }
    let mut dialog = Dialog::with_layout(title, Mode::Choose(rows), grouped)?;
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
    DEFAULT_LABELS.confirm_choice(title, message, back, action)
}

pub fn notice(title: &str, message: &str) -> RemoteResult<()> {
    DEFAULT_LABELS.notice(title, message)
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
    Dialog::new(title, Mode::Waiting(message, None))?.run_until(&[], |_| {
        if last_lock_check.elapsed() >= Duration::from_millis(500) {
            if !super::phone::can_return_to_hub() {
                return Ok(DialogStep::Stop);
            }
            last_lock_check = Instant::now();
        }
        result = check();
        Ok(if result.is_some() {
            DialogStep::Stop
        } else {
            DialogStep::Wait
        })
    })?;
    Ok(result)
}

fn connection_message(stage: ClientStage) -> &'static str {
    match stage {
        ClientStage::Setup => "Preparing viewer",
        ClientStage::Connect => "Contacting server",
        ClientStage::Relay => "Waiting for relay",
        ClientStage::Negotiate => "Verifying desktop",
        ClientStage::FirstFrame => "Waiting for first frame",
        _ => "Opening desktop",
    }
}

/// Fast local connections should never flash a second window. Once visible,
/// redraw only on a stage change or elapsed second, preserving user scrolling.
pub(super) fn wait_for_connection(
    target: &str,
    updates: Receiver<ClientStage>,
) -> RemoteResult<bool> {
    let started = Instant::now();
    let grace = Duration::from_millis(350);
    let mut stage = ClientStage::Setup;
    loop {
        match updates.recv_timeout(grace.saturating_sub(started.elapsed())) {
            Ok(next) => stage = next,
            Err(RecvTimeoutError::Disconnected) => return Ok(super::phone::can_return_to_hub()),
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    if !super::phone::can_return_to_hub() {
        return Ok(false);
    }
    let drain = |stage: &mut ClientStage| loop {
        match updates.try_recv() {
            Ok(next) => *stage = next,
            Err(TryRecvError::Disconnected) => return true,
            Err(TryRecvError::Empty) => return false,
        }
    };
    if drain(&mut stage) {
        return Ok(true);
    }
    let mut shown = (stage, started.elapsed().as_secs());
    let mut dialog = Dialog::new("Connecting", Mode::Waiting(target, Some(shown)))?;
    let mut last_lock_check = Instant::now();
    let answer = dialog.run_until(&[], |dialog| {
        if last_lock_check.elapsed() >= Duration::from_millis(500) {
            if !super::phone::can_return_to_hub() {
                return Ok(DialogStep::Stop);
            }
            last_lock_check = Instant::now();
        }
        if drain(&mut stage) {
            return Ok(if super::phone::can_return_to_hub() {
                DialogStep::Handoff
            } else {
                DialogStep::Stop
            });
        }
        let now = (stage, started.elapsed().as_secs());
        if shown != now {
            shown = now;
            dialog.mode = Mode::Waiting(target, Some(shown));
            dialog.draw(&[])?;
        }
        Ok(DialogStep::Wait)
    })?;
    Ok(matches!(answer, Answer::Finished))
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
    Waiting(&'a str, Option<(ClientStage, u64)>),
    // Has its own non-blocking event loop alongside the phone session.
    Phone,
}
enum DialogStep {
    Wait,
    Stop,
    Handoff,
}
enum Answer {
    Cancelled,
    Finished,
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
    surface: Box<dyn canvas::Window>,
    labels: &'static DialogLabels,
    width: usize,
    height: usize,
    title: &'a str,
    mode: Mode<'a>,
    typed: Zeroizing<String>,
    matches: Vec<usize>,
    selected: usize,
    first: usize,
    accept: bool,
    message_lines: Vec<String>,
    message_offset: usize,
    font: String,
    palette: ShellPalette,
    quality_error: Option<String>,
    // Pinned actions target the same searchable rows as keyboard navigation.
    shortcuts: Vec<(usize, u8, &'static str)>,
    pressed: Option<Hit>,
    hover: Option<Hit>,
    hub: Option<Hub>,
    devices: Option<Devices>,
}

impl<'a> Dialog<'a> {
    fn new(title: &'a str, mode: Mode<'a>) -> RemoteResult<Self> {
        Self::with_layout(title, mode, false)
    }

    fn with_layout(title: &'a str, mode: Mode<'a>, grouped: bool) -> RemoteResult<Self> {
        validate_line(title)?;
        let message = match &mode {
            Mode::Confirm(message, ..)
            | Mode::Notice(message)
            | Mode::Waiting(message, _)
            | Mode::Input { message, .. } => *message,
            _ => "",
        };
        if message.len() > 24 * 1024 {
            return Err(invalid("Remote prompt exceeds 24 KiB").into());
        }
        let role = match mode {
            Mode::Phone => Role::Sharing,
            Mode::Waiting(..) => Role::Waiting,
            Mode::Input { secret: true, .. } => Role::Secret,
            _ => Role::Dialog,
        };
        let (mut width, mut height, mut message_lines) = (0, 0, Vec::new());
        // Keep disk I/O out of the X11 focus handoff and first paint.
        let config = Config::load_from_file(Config::resolve_load_path()).unwrap_or_default();
        let surface = canvas::open(
            crate::wayland_session(),
            title,
            role,
            |available_width, available_height| {
                if available_width < 320 || available_height < 240 {
                    return Err(invalid("remote surface needs at least a 320×240 display").into());
                }
                width = usize::from(available_width)
                    .saturating_sub(48)
                    .clamp(
                        320,
                        match mode {
                            Mode::Phone => 760,
                            Mode::Waiting(_, Some(_)) => 520,
                            _ => 1040,
                        },
                    )
                    .min(usize::from(available_width));
                message_lines = wrap_message(message, width - PAD * 2);
                let preferred_height = match mode {
                    Mode::Phone => 424,
                    Mode::Choose(rows) => hub::preferred_list_height(rows.len(), grouped),
                    Mode::Input { .. } => (280 + message_lines.len().min(12) * 25).clamp(330, 600),
                    Mode::Waiting(_, Some(_)) => 204 + message_lines.len().clamp(2, 8) * 25,
                    Mode::Confirm(..) | Mode::Notice(_) | Mode::Waiting(..) => {
                        (200 + message_lines.len().min(16) * 25).clamp(300, 690)
                    }
                };
                height = usize::from(available_height)
                    .saturating_sub(64)
                    .clamp(240, preferred_height)
                    .min(usize::from(available_height));
                Ok((width, height))
            },
        )?;
        Ok(Self::from_surface(
            title,
            mode,
            surface,
            (width, height),
            message_lines,
            &config,
        ))
    }

    fn from_surface(
        title: &'a str,
        mode: Mode<'a>,
        surface: Box<dyn canvas::Window>,
        (width, height): (usize, usize),
        message_lines: Vec<String>,
        config: &Config,
    ) -> Self {
        // Reserve the full admitted input so typing never reallocates a secret.
        let mut typed = Zeroizing::new(String::with_capacity(MAX_INPUT));
        if let Mode::Input { initial, .. } = &mode {
            typed.push_str(initial);
        }
        let matches = match &mode {
            Mode::Choose(rows) => (0..rows.len()).collect(),
            _ => Vec::new(),
        };
        Self {
            surface,
            labels: &DEFAULT_LABELS,
            width,
            height,
            title,
            mode,
            typed,
            matches,
            selected: 0,
            first: 0,
            accept: false,
            message_lines,
            message_offset: 0,
            font: config.system_ui_font().to_owned(),
            palette: ShellPalette::for_dark(!matches!(config.ui_theme(), "glass" | "paper")),
            quality_error: None,
            shortcuts: Vec::new(),
            pressed: None,
            hover: None,
            hub: None,
            devices: None,
        }
    }

    fn filter(&mut self) {
        if let Mode::Choose(rows) = self.mode {
            if self.grouped() {
                self.filter_grouped(false);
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

    fn run_choice(&mut self) -> RemoteResult<Option<usize>> {
        match self.run(&[])? {
            Answer::Choice(index) => Ok(Some(index)),
            _ => Ok(None),
        }
    }

    fn run(&mut self, qualities: &[StreamQuality]) -> RemoteResult<Answer> {
        self.run_until(qualities, |_| Ok(DialogStep::Wait))
    }

    fn run_until(
        &mut self,
        qualities: &[StreamQuality],
        mut step: impl FnMut(&mut Self) -> RemoteResult<DialogStep>,
    ) -> RemoteResult<Answer> {
        self.draw(qualities)?;
        let mut handoff = None;
        loop {
            if handoff.is_none() {
                match step(self)? {
                    DialogStep::Wait => {}
                    DialogStep::Stop => return Ok(Answer::Cancelled),
                    // A cancel may already be queued behind a slow stage redraw.
                    // Reuse normal event handling without repainting or refocusing
                    // a closing dialog. Bound the work even under constant motion.
                    DialogStep::Handoff => handoff = Some(MAX_DIALOG_EVENTS),
                }
            }
            let event = if let Some(left) = &mut handoff {
                if *left == 0 {
                    return Ok(Answer::Finished);
                }
                *left -= 1;
                let Some(event) = self.surface.next_event(Some(0))? else {
                    return Ok(Answer::Finished);
                };
                event
            } else if let Some(event) = self.next_event(qualities)? {
                event
            } else {
                continue;
            };
            let redraw = |dialog: &mut Self| {
                if handoff.is_none() {
                    dialog.draw(qualities)
                } else {
                    Ok(())
                }
            };
            match event {
                Event::Redraw => redraw(self)?,
                Event::Close => return Ok(Answer::Cancelled),
                Event::FocusOut { lost: lost_focus } => {
                    // A grab can temporarily take focus, e.g. for the lock
                    // screen. Never retain a pending click or a positive
                    // confirmation across it. Another window taking normal
                    // focus dismisses the top-level, override-redirect menu.
                    let changed = self.pressed.is_some() || self.hover.is_some() || self.accept;
                    self.pressed = None;
                    self.hover = None;
                    self.accept = false;
                    if lost_focus && matches!(self.mode, Mode::Input { secret: true, .. }) {
                        return Ok(Answer::Cancelled);
                    }
                    if let Some(hub) = &mut self.hub {
                        hub.last_click = None;
                        if lost_focus {
                            return Ok(Answer::Cancelled);
                        }
                    }
                    if changed {
                        redraw(self)?;
                    }
                }
                Event::Motion(x, y) => {
                    let hover = self.hit(x, y);
                    if hover != self.hover {
                        self.hover = hover;
                        redraw(self)?;
                    }
                }
                Event::Leave if self.hover.take().is_some() => redraw(self)?,
                Event::Button {
                    detail: 1,
                    pressed: false,
                    x,
                    y,
                    time,
                } => {
                    if let Some(hit) = self.pressed.take() {
                        if self.hit(x, y) == Some(hit)
                            && let Some(answer) = self.release(hit, time, x, y)
                        {
                            return Ok(answer);
                        }
                        redraw(self)?;
                    }
                }
                Event::Button {
                    detail,
                    pressed: true,
                    x,
                    y,
                    time,
                } => {
                    let was_pressed = self.pressed.take().is_some();
                    if detail == 1 && self.hub.is_none() && handoff.is_none() {
                        self.surface.focus_click(time)?;
                    }
                    if matches!(detail, 4 | 5) && self.grouped() {
                        self.hover = None;
                        if let Some(hub) = &mut self.hub {
                            hub.last_click = None;
                        }
                    }
                    match detail {
                        4 if matches!(self.mode, Mode::Choose(_)) => self.move_selection(-1),
                        5 if matches!(self.mode, Mode::Choose(_)) => self.move_selection(1),
                        4 => self.scroll_message(-1),
                        5 => self.scroll_message(1),
                        1 => self.pressed = self.hit(x, y),
                        _ if was_pressed && matches!(self.mode, Mode::Waiting(..)) => {}
                        _ => continue,
                    }
                    redraw(self)?;
                }
                Event::Key {
                    base,
                    symbol,
                    shift,
                    control,
                } => {
                    if let Some(hub) = &mut self.hub {
                        hub.last_click = None;
                    }
                    self.quality_error = None;
                    self.pressed = None;
                    self.hover = None;
                    if control
                        && base == u32::from(b'u')
                        && (matches!(self.mode, Mode::Choose(_))
                            || matches!(self.mode, Mode::Input { secret: false, .. }))
                    {
                        self.typed.clear();
                        self.filter();
                        redraw(self)?;
                        continue;
                    }
                    if control
                        && let Some(&(index, _, _)) = self
                            .shortcuts
                            .iter()
                            .find(|(_, key, _)| base == u32::from(*key))
                    {
                        return Ok(Answer::Choice(index));
                    }
                    let accepts_text =
                        matches!(self.mode, Mode::Choose(_) | Mode::Input { .. }) && !control;
                    match symbol {
                        0xff1b if self.grouped() && !self.typed.is_empty() => {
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
                        0xff09 | 0xfe20 if self.grouped() => {
                            self.next_group(shift || symbol == 0xfe20)
                        }
                        0xff0d | 0xff8d if self.hub.is_some() && control => {
                            if let Some(index) = self.selected_saved() {
                                return Ok(Answer::View(index));
                            }
                        }
                        0xff0d | 0xff8d => match self.mode {
                            Mode::Phone | Mode::Waiting(..) => {}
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
                    redraw(self)?;
                }
                _ => {}
            }
        }
    }

    fn draw(&mut self, qualities: &[StreamQuality]) -> RemoteResult<()> {
        let mut canvas =
            self.surface
                .canvas(self.width, self.height, self.palette.panel, &self.font);
        canvas.rect(0, 0, self.width, 4, self.palette.accent);
        let left = if self.grouped() && self.width < 600 {
            12
        } else {
            PAD
        };
        let right = if self.grouped() {
            self.shortcut_buttons()
                .map(|(_, _, x)| x.saturating_sub(8))
                .min()
                .unwrap_or(self.width - left)
        } else {
            self.width - left
        };
        canvas.title(
            left,
            if self.grouped() && self.height < 355 {
                7
            } else {
                23
            },
            self.title,
            self.palette.ink,
            right.saturating_sub(left),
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
            Mode::Notice(_) | Mode::Waiting(..) | Mode::Confirm(..) => {
                self.draw_message(&mut canvas);
                self.draw_prompt_actions(&mut canvas);
            }
        }
        self.surface.draw(&canvas)
    }

    fn message_layout(&self) -> (usize, usize, usize) {
        let y = if matches!(self.mode, Mode::Waiting(_, Some(_))) {
            106
        } else if self.height < 270 {
            62
        } else {
            82
        };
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
        if let Mode::Waiting(_, Some((stage, seconds))) = self.mode {
            // Keep the current phase visible even when a long address scrolls.
            let p = self.palette;
            canvas.rect(PAD, 56, available, 38, p.field);
            canvas.rect(PAD, 56, 4, 38, p.accent);
            canvas.text(
                PAD + 13,
                64,
                connection_message(stage),
                16.0,
                p.ink,
                available - 80,
            );
            canvas.text(
                self.width - PAD - 54,
                65,
                &format!("{seconds}s"),
                15.0,
                p.muted_ink,
                50,
            );
        }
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
                self.labels.scroll,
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
    fn connection_handoff_honours_queued_cancel_without_redrawing_or_waiting() {
        struct Surface {
            events: std::vec::IntoIter<Event>,
            drawn: bool,
            polls: usize,
        }
        impl canvas::Window for Surface {
            fn next_event(&mut self, timeout: Option<u16>) -> RemoteResult<Option<Event>> {
                assert_eq!(timeout, Some(0));
                self.polls += 1;
                assert!(self.polls <= MAX_DIALOG_EVENTS);
                Ok(self.events.next())
            }
            fn draw(&mut self, _: &Canvas<'_>) -> RemoteResult<()> {
                assert!(!self.drawn, "handoff must not repaint the closing window");
                self.drawn = true;
                Ok(())
            }
            fn focus_click(&self, _: u32) -> RemoteResult<()> {
                panic!("handoff must not take focus back");
            }
            fn focus_invitation(&mut self) -> RemoteResult<()> {
                unreachable!()
            }
            fn status_strip(&mut self, _: (usize, usize)) -> RemoteResult<()> {
                unreachable!()
            }
            fn dismiss(&mut self) -> RemoteResult<()> {
                unreachable!()
            }
        }
        let finish = |events: Vec<Event>| {
            let mut dialog = Dialog::from_surface(
                "Connecting",
                Mode::Waiting("Office", Some((ClientStage::FirstFrame, 1))),
                Box::new(Surface {
                    events: events.into_iter(),
                    drawn: false,
                    polls: 0,
                }),
                (520, 280),
                vec!["Office".into()],
                &Config::default(),
            );
            dialog.run_until(&[], |_| Ok(DialogStep::Handoff)).unwrap()
        };
        let escape = Event::Key {
            base: 0xff1b,
            symbol: 0xff1b,
            control: false,
            shift: false,
        };
        let button = |detail, pressed, x| Event::Button {
            detail,
            pressed,
            x,
            y: 240,
            time: 1,
        };
        let (down, up) = (button(1, true, 45), button(1, false, 45));
        // Four Wayland wheel frames can expand to 64 translated events.
        for cancel in [vec![escape], vec![down, up]] {
            let mut queued = vec![button(5, true, 45); 4 * 16];
            queued.extend(cancel);
            assert!(matches!(finish(queued), Answer::Cancelled));
        }
        let mut full = vec![Event::Redraw; MAX_DIALOG_EVENTS - 1];
        full.push(escape);
        for queued in [
            full,
            vec![Event::Motion(10, 20), escape],
            vec![Event::Redraw, Event::Close],
            vec![down, up],
        ] {
            assert!(matches!(finish(queued), Answer::Cancelled));
        }
        for queued in [
            vec![down, Event::FocusOut { lost: true }, up],
            vec![down, button(1, false, 1)],
            vec![down, button(3, true, 45), up],
            vec![down, button(7, true, 45), up],
            vec![Event::Motion(10, 20); MAX_DIALOG_EVENTS + 1],
        ] {
            assert!(matches!(finish(queued), Answer::Finished));
        }
    }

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
