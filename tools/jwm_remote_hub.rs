//! Interaction and layout of the Remote Control chooser. All network
//! updates are applied on this thread without retargeting a selection.
use super::Event;
use super::{Answer, Canvas, Dialog, FOOT, Interaction, Mode, PAD, ROW, StreamQuality, TOP};
use crate::access_ui::CopyPreset;
use crate::checks::{Checks, Computer, Registration};
use jwm::remote::RemoteResult;
use jwm::remote::peer_probe::ProbeTarget;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Hit {
    Open(usize),
    Select(usize),
    Quality(usize, isize),
    View(usize),
    Copies(usize, CopyPreset),
    Options(usize),
    Group(usize),
    Status(usize),
    Clear,
    Check,
    Guide,
    Accept,
    Cancel,
}

pub(super) struct Hub {
    computers: Vec<Computer>,
    checks: Checks,
    group: usize,
    counts: [usize; 2],
    // Checks arrive asynchronously. A disappearing row may return on the
    // same refresh, but another computer must never inherit its selection.
    waiting_for: Option<usize>,
    status_filter: bool,
    last_check: Option<Instant>,
    pub(super) last_click: Option<(usize, u32, i16, i16)>,
}

const DEVICE_GROUPS: [(&str, &str); 5] = [
    ("All", "All"),
    ("Computers", "PCs"),
    ("Browsers", "Web"),
    ("Wake", "Wake"),
    ("Tools", "Tools"),
];

pub(super) struct Devices {
    // Include any error row in its own category so a failed lookup is
    // distinguishable from having no devices.
    ranges: [std::ops::Range<usize>; DEVICE_GROUPS.len()],
    group: usize,
}

impl Devices {
    pub(super) fn new([browsers, wake, tools]: [usize; 3], len: usize) -> Self {
        Self {
            ranges: [0..len, 0..browsers, browsers..wake, wake..tools, tools..len],
            group: 0,
        }
    }

    fn matches(&self, rows: &[String], query: &str) -> Vec<usize> {
        let words: Vec<_> = query.split_whitespace().collect();
        self.ranges[self.group]
            .clone()
            .filter(|&index| {
                if words.is_empty() {
                    return true;
                }
                let row = rows[index].to_lowercase();
                words.iter().all(|word| row.contains(word))
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Term<'a> {
    Word(&'a str),
    Ready,
    Busy,
    Online,
    Offline,
    Unknown,
    Relay,
    Lan,
    Ssh,
    Saved,
    Recent,
    Tools,
}

// Three non-overlapping groups cover all saved computers. Ready and Busy
// further narrow Online on relays that report occupancy.
const FILTERS: [(&str, &str); 5] = [
    ("Online", "is:online"),
    ("Offline", "is:offline"),
    ("Unknown", "is:unknown"),
    ("Ready", "is:ready"),
    ("Busy", "is:busy"),
];

fn toggle_status(query: &str, filter: &str) -> String {
    let mut active = false;
    let mut words = Vec::new();
    for word in query.split_whitespace() {
        let normalized = word.to_lowercase();
        let term = Term::parse(&normalized);
        if term.is_status() {
            active |= term == Term::parse(filter);
        } else {
            words.push(word);
        }
    }
    if !active {
        words.push(filter);
    }
    words.join(" ")
}

impl<'a> Term<'a> {
    fn parse(word: &'a str) -> Self {
        match word.split_once([':', '：']) {
            Some(("is" | "状态", "ready" | "就绪" | "可用")) => Self::Ready,
            Some(("is" | "状态", "busy" | "忙碌" | "使用中")) => Self::Busy,
            Some(("is" | "状态", "online" | "在线")) => Self::Online,
            Some(("is" | "状态", "offline" | "离线")) => Self::Offline,
            Some(("is" | "状态", "unknown" | "未知")) => Self::Unknown,
            Some(("via" | "方式", "relay" | "中继")) => Self::Relay,
            Some(("via" | "方式", "lan" | "局域网")) => Self::Lan,
            Some(("via" | "方式", "ssh")) => Self::Ssh,
            Some(("in" | "分组", "saved" | "已保存")) => Self::Saved,
            Some(("in" | "分组", "recent" | "最近")) => Self::Recent,
            Some(("in" | "分组", "tools" | "工具")) => Self::Tools,
            _ => Self::Word(word),
        }
    }

    fn is_status(self) -> bool {
        matches!(
            self,
            Self::Ready | Self::Busy | Self::Online | Self::Offline | Self::Unknown
        )
    }

    fn matches(
        self,
        text: &str,
        computer: Option<&Computer>,
        status: Option<Registration>,
    ) -> bool {
        let online = status.and_then(Registration::online);
        match self {
            Self::Word(word) => text.contains(word),
            Self::Ready => computer.is_some_and(|c| c.saved) && status == Some(Registration::Ready),
            Self::Busy => computer.is_some_and(|c| c.saved) && status == Some(Registration::Busy),
            Self::Online => computer.is_some_and(|c| c.saved) && online == Some(true),
            Self::Offline => computer.is_some_and(|c| c.saved) && online == Some(false),
            Self::Unknown => computer.is_some_and(|c| c.saved) && online.is_none(),
            // Recent relay routes lack saved credentials and use a Direct
            // reachability probe too. The target's relay flag is authoritative.
            Self::Relay => computer.is_some_and(|c| c.is_relay),
            Self::Lan => {
                computer.is_some_and(|c| !c.is_relay && matches!(c.probe, ProbeTarget::Direct(_)))
            }
            Self::Ssh => computer.is_some_and(|c| matches!(c.probe, ProbeTarget::Ssh(_))),
            Self::Saved => computer.is_some_and(|c| c.saved),
            Self::Recent => computer.is_some_and(|c| !c.saved),
            Self::Tools => computer.is_none(),
        }
    }
}

impl Hub {
    pub(super) fn new(computers: Vec<Computer>, resume: Option<usize>) -> Self {
        let saved = computers.iter().filter(|c| c.saved).count();
        let counts = [saved, computers.len() - saved];
        let group = if let Some(c) = resume.and_then(|i| computers.get(i)) {
            usize::from(!c.saved)
        } else if saved > 0 {
            0
        } else if !computers.is_empty() {
            1
        } else {
            2
        };
        Self {
            checks: Checks::new(&computers),
            computers,
            group,
            counts,
            waiting_for: None,
            status_filter: false,
            last_check: None,
            last_click: None,
        }
    }

    fn includes(&self, index: usize) -> bool {
        self.computers
            .get(index)
            .map_or(self.group == 2, |computer| {
                self.group == usize::from(!computer.saved)
            })
    }

    fn status_counts(&self) -> Option<[usize; FILTERS.len()]> {
        let mut counts = [0; FILTERS.len()];
        let terms = FILTERS.map(|(_, token)| Term::parse(token));
        let mut checked = false;
        for (i, c) in self.computers.iter().enumerate().filter(|(_, c)| c.saved) {
            let registration = self.checks.registration(i);
            checked |= c.is_relay && registration.is_some();
            for (count, term) in counts.iter_mut().zip(terms) {
                *count += usize::from(term.matches("", Some(c), registration));
            }
        }
        checked.then_some(counts)
    }

    fn matches(&mut self, rows: &[String], query: &str) -> Vec<usize> {
        let terms: Vec<_> = query.split_whitespace().map(Term::parse).collect();
        let search_text = terms.iter().any(|term| matches!(term, Term::Word(_)));
        self.status_filter = terms.iter().any(|t| t.is_status());
        (0..rows.len())
            .filter(|&index| {
                if terms.is_empty() {
                    return self.includes(index);
                }
                let computer = self.computers.get(index);
                let status = computer.and_then(|_| self.checks.registration(index));
                let row = if search_text {
                    rows[index].to_lowercase()
                } else {
                    String::new()
                };
                terms
                    .iter()
                    .all(|term| term.matches(&row, computer, status))
            })
            .collect()
    }
}

fn selection_after_filter(
    previous: Option<usize>,
    waiting: &mut Option<usize>,
    matches: &[usize],
    background: bool,
) -> usize {
    let pending = waiting.take();
    if let Some(index) = previous.or(pending) {
        if let Some(position) = matches.iter().position(|&i| i == index) {
            return position;
        }
        if background {
            *waiting = Some(index);
            // All actions resolve through matches.get(selected).
            return matches.len();
        }
    }
    0
}

// Keep the highlighted computer in the same visual slot as checks
// insert or remove matching rows above it. Leave no blank page at the end.
fn first_after_filter(
    first: usize,
    selected: usize,
    next_selected: usize,
    count: usize,
    visible: usize,
) -> usize {
    let start = if next_selected < count {
        let slot = selected.saturating_sub(first).min(visible - 1);
        next_selected.saturating_sub(slot)
    } else {
        first
    };
    start.min(count.saturating_sub(visible))
}

#[derive(Clone, Copy)]
struct Rect(usize, usize, usize, usize);

impl Rect {
    fn contains(self, x: usize, y: usize) -> bool {
        (self.0..self.0 + self.2).contains(&x) && (self.1..self.1 + self.3).contains(&y)
    }
}

struct Layout {
    width: usize,
    height: usize,
    top: usize,
    row: usize,
    foot: usize,
    pad: usize,
}

pub(super) fn preferred_list_height(rows: usize, grouped: bool) -> usize {
    let layout = Layout::new(1040, 690, grouped);
    (layout.top + layout.row * rows.clamp(3, 8) + layout.foot).min(690)
}

impl Layout {
    fn new(width: usize, height: usize, grouped: bool) -> Self {
        let compact = height < 355;
        let (top, row, foot) = match (grouped, compact) {
            (false, true) => (TOP, 54, 46),
            (false, false) => (TOP, ROW, FOOT),
            (true, true) => (133, 54, 46),
            (true, false) => (190, 68, 66),
        };
        Self {
            width,
            height,
            top,
            row,
            foot,
            pad: if grouped && width < 600 { 12 } else { PAD },
        }
    }
    fn visible(&self) -> usize {
        ((self.height - self.top - self.foot) / self.row).max(1)
    }
    fn check(&self) -> Rect {
        let width = if self.width < 490 { 88 } else { 166 };
        Rect(
            self.width - self.pad - width,
            self.top - 106 + if self.top < 150 { 22 } else { 0 },
            width,
            if self.top < 150 { 33 } else { 40 },
        )
    }
    fn search(&self, devices: bool) -> Rect {
        let Rect(left, y, _, height) = self.check();
        let right = if devices {
            self.width - self.pad
        } else {
            left - 10
        };
        Rect(self.pad, y, right - self.pad, height)
    }
    fn clear(&self, devices: bool) -> Rect {
        let Rect(x, y, w, h) = self.search(devices);
        Rect(x + w - 30, y, 30, h)
    }
    fn group(&self, index: usize) -> Rect {
        self.tab(index, 3, 136)
    }
    fn device_group(&self, index: usize) -> Rect {
        self.tab(index, DEVICE_GROUPS.len(), 196)
    }
    fn tab(&self, index: usize, count: usize, max_width: usize) -> Rect {
        let width = ((self.width - 2 * self.pad - (count - 1) * 6) / count).min(max_width);
        let h = if self.top < 150 { 29 } else { 36 };
        Rect(self.pad + index * (width + 6), self.top - h - 10, width, h)
    }
    fn status(&self, index: usize) -> Option<Rect> {
        let Rect(x, y, w, h) = self.group(2);
        let left = x + w + 20;
        let room = (self.width - self.pad).saturating_sub(left) + 6;
        // Keep all three mutually exclusive states together. Only offer
        // the Ready / Busy subsets if both labels and counts fit.
        let count = if room >= FILTERS.len() * 108 {
            FILTERS.len()
        } else {
            3
        };
        let step = (room / count).min(120);
        (step >= 108 && index < count).then(|| Rect(left + index * step, y, step - 6, h))
    }
    fn quality(&self, y: usize) -> Option<Rect> {
        (self.width >= 530).then(|| {
            let width = if self.width < 760 { 115 } else { 142 };
            Rect(
                self.width - self.pad - width - 8,
                y + (self.row - 42) / 2,
                width,
                36,
            )
        })
    }
    // Keep the three primary targets on compact monitors. F3 and F4
    // remain available even when there is no room for their buttons.
    fn copy_buttons(&self) -> impl Iterator<Item = (Rect, CopyPreset)> {
        let Rect(left, y, width, h) = self.footer(2);
        [CopyPreset::FromHost, CopyPreset::BothWays]
            .into_iter()
            .enumerate()
            .filter_map(move |(index, preset)| {
                let x = left.checked_sub((index + 1) * (width + 8))?;
                (x >= self.pad).then_some((Rect(x, y, width, h), preset))
            })
    }

    fn footer(&self, from_right: usize) -> Rect {
        let wide = self.width >= 610;
        let right = self.width - self.pad;
        let width = if wide { 140 } else { 90 };
        let h = if self.foot < 50 { 32 } else { 38 };
        Rect(
            right - width - from_right * (width + 8),
            self.height - (self.foot + h) / 2,
            width,
            h,
        )
    }
}

impl Dialog<'_> {
    pub(super) fn grouped(&self) -> bool {
        self.hub.is_some() || self.devices.is_some()
    }

    pub(super) fn filter_grouped(&mut self, background: bool) {
        let Mode::Choose(rows) = self.mode else {
            return;
        };
        let previous = self.matches.get(self.selected).copied();
        let (next, selected) = if let Some(hub) = &mut self.hub {
            if background && !hub.status_filter {
                return;
            }
            let next = hub.matches(rows, &self.typed.to_lowercase());
            if background && next == self.matches {
                return;
            }
            hub.last_click = None;
            let selected =
                selection_after_filter(previous, &mut hub.waiting_for, &next, background);
            (next, selected)
        } else if let Some(devices) = &self.devices {
            let next = devices.matches(rows, &self.typed.to_lowercase());
            let selected = selection_after_filter(previous, &mut None, &next, false);
            (next, selected)
        } else {
            return;
        };
        self.pressed = None;
        self.hover = None;
        self.first = first_after_filter(
            self.first,
            self.selected,
            selected,
            next.len(),
            self.visible(),
        );
        self.selected = selected;
        self.matches = next;
    }

    fn layout(&self) -> Layout {
        Layout::new(self.width, self.height, self.grouped())
    }

    pub(super) fn visible(&self) -> usize {
        self.layout().visible()
    }

    pub(super) fn selected_saved(&self) -> Option<usize> {
        let index = *self.matches.get(self.selected)?;
        self.hub
            .as_ref()?
            .computers
            .get(index)?
            .saved
            .then_some(index)
    }

    pub(super) fn next_event(
        &mut self,
        qualities: &[StreamQuality],
    ) -> RemoteResult<Option<Event>> {
        let timeout = if let Some(hub) = self.hub.as_mut() {
            let dirty = hub.checks.update();
            let timeout = hub.checks.wake_after_ms();
            if dirty {
                self.filter_grouped(true);
                self.draw(qualities)?;
            }
            timeout
        } else {
            matches!(self.mode, Mode::Waiting(..)).then_some(50)
        };
        self.surface.next_event(timeout)
    }

    // Draw and hit-test prompt actions with the same geometry and interaction
    // states as the chooser, including a cancellable network wait.
    fn prompt_actions(&self) -> [Option<(Rect, Hit, &str, bool)>; 2] {
        let top = self.height - FOOT + 4;
        let full = Rect(PAD, top, self.width - PAD * 2, 38);
        let (back, action, accept) = match self.mode {
            Mode::Confirm(_, back, action) => (back, action, self.accept),
            Mode::Input { .. } => ("Esc  Cancel", "Enter  Continue", true),
            Mode::Notice(_) => return [Some((full, Hit::Accept, "Enter  Done", true)), None],
            Mode::Waiting(..) => return [Some((full, Hit::Cancel, "Esc  Cancel", true)), None],
            _ => return [None, None],
        };
        let width = self.width / 2 - PAD - 8;
        [
            Some((Rect(PAD, top, width, 38), Hit::Cancel, back, !accept)),
            Some((
                Rect(self.width / 2 + 8, top, width, 38),
                Hit::Accept,
                action,
                accept,
            )),
        ]
    }

    pub(super) fn draw_prompt_actions(&self, c: &mut Canvas<'_>) {
        for (rect, hit, label, selected) in self.prompt_actions().into_iter().flatten() {
            self.button(c, rect, hit, label, selected);
        }
    }

    pub(super) fn hit(&self, x: i16, y: i16) -> Option<Hit> {
        let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
        let l = self.layout();
        if !matches!(self.mode, Mode::Choose(_)) {
            return self
                .prompt_actions()
                .into_iter()
                .flatten()
                .find_map(|(rect, hit, _, _)| rect.contains(x, y).then_some(hit));
        }
        if self.grouped() {
            if !self.typed.is_empty() && l.clear(self.devices.is_some()).contains(x, y) {
                return Some(Hit::Clear);
            }
            for (index, _, left) in self.shortcut_buttons() {
                if Rect(left, 16, 148, 40).contains(x, y) {
                    return Some(Hit::Open(index));
                }
            }
        }
        if self.devices.is_some() {
            for index in 0..DEVICE_GROUPS.len() {
                if l.device_group(index).contains(x, y) {
                    return Some(Hit::Group(index));
                }
            }
        }
        if let Some(hub) = &self.hub {
            if l.check().contains(x, y) {
                return Some(if hub.computers.is_empty() {
                    Hit::Guide
                } else {
                    Hit::Check
                });
            }
            for index in 0..3 {
                if l.group(index).contains(x, y) {
                    return Some(Hit::Group(index));
                }
            }
            for index in 0..FILTERS.len() {
                if l.status(index).is_some_and(|r| r.contains(x, y))
                    && hub.status_counts().is_some()
                {
                    return Some(Hit::Status(index));
                }
            }
            if let Some(index) = self.selected_saved() {
                if l.footer(0).contains(x, y) {
                    return Some(Hit::Open(index));
                }
                if l.footer(2).contains(x, y) {
                    return Some(Hit::Options(index));
                }
                if l.footer(1).contains(x, y) {
                    return Some(Hit::View(index));
                }
                if let Some((_, preset)) = l.copy_buttons().find(|(rect, _)| rect.contains(x, y)) {
                    return Some(Hit::Copies(index, preset));
                }
            }
        }
        if !(l.pad..self.width - l.pad).contains(&x) || y < l.top || y >= self.height - l.foot {
            return None;
        }
        let slot = (y - l.top) / l.row;
        if slot >= l.visible() || (y - l.top) % l.row >= l.row - 6 {
            return None;
        }
        let index = *self.matches.get(self.first + slot)?;
        if let Some(hub) = &self.hub
            && index < hub.computers.len()
            && let Some(rect) = l.quality(l.top + slot * l.row)
            && (rect.0..rect.0 + rect.2).contains(&x)
        {
            return rect.contains(x, y).then_some(Hit::Quality(
                index,
                if x < rect.0 + rect.2 / 2 { -1 } else { 1 },
            ));
        }
        Some(self.row_hit(index))
    }

    fn row_hit(&self, index: usize) -> Hit {
        if self
            .hub
            .as_ref()
            .and_then(|h| h.computers.get(index))
            .is_some_and(|c| c.saved)
        {
            Hit::Select(index)
        } else {
            Hit::Open(index)
        }
    }

    pub(super) fn release(&mut self, hit: Hit, time: u32, x: i16, y: i16) -> Option<Answer> {
        if let Some(hub) = &mut self.hub {
            let previous = hub.last_click.take();
            if let Hit::Select(index) = hit {
                if previous.is_some_and(|(i, then, px, py)| {
                    i == index
                        && time.wrapping_sub(then) <= 400
                        && x.abs_diff(px) <= 5
                        && y.abs_diff(py) <= 5
                }) {
                    return Some(Answer::Choice(index));
                }
                hub.last_click = Some((index, time, x, y));
            }
        }
        self.activate(hit)
    }

    pub(super) fn activate(&mut self, hit: Hit) -> Option<Answer> {
        self.pressed = None;
        self.quality_error = None;
        match hit {
            Hit::Cancel => return Some(Answer::Cancelled),
            Hit::Accept => return Some(self.accept_answer()),
            Hit::Open(index) => return Some(Answer::Choice(index)),
            Hit::Options(index) => return Some(Answer::Options(index)),
            Hit::View(index) => return Some(Answer::View(index)),
            Hit::Copies(index, preset) => return Some(Answer::Copies(index, preset)),
            Hit::Guide => return Some(Answer::Guide),
            Hit::Select(index) | Hit::Quality(index, _) => {
                self.selected = self.matches.iter().position(|&i| i == index)?;
                if let Hit::Quality(_, step) = hit {
                    return Some(Answer::Quality(index, step));
                }
            }
            Hit::Check => {
                let hub = self.hub.as_mut()?;
                // A held F5 can otherwise authenticate many times a second.
                if hub.checks.checking_relays()
                    || hub
                        .last_check
                        .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
                {
                    return None;
                }
                hub.last_check = Some(Instant::now());
                hub.checks.refresh(&hub.computers, true);
                self.filter_grouped(true);
            }
            Hit::Status(index) => {
                let query = toggle_status(&self.typed, FILTERS[index].1);
                if query.len() <= super::MAX_INPUT {
                    self.hub.as_mut()?.group = 0;
                    self.typed.clear();
                    self.typed.push_str(&query);
                    self.filter();
                }
            }
            Hit::Group(group) if self.devices.is_some() => {
                self.devices.as_mut()?.group = group;
                self.filter();
            }
            Hit::Group(_) | Hit::Clear => {
                if let Hit::Group(group) = hit {
                    self.hub.as_mut()?.group = group;
                }
                self.typed.clear();
                self.filter();
            }
        }
        None
    }

    pub(super) fn next_group(&mut self, reverse: bool) {
        let (group, count) = if let Some(hub) = &self.hub {
            (hub.group, 3)
        } else if let Some(devices) = &self.devices {
            (devices.group, DEVICE_GROUPS.len())
        } else {
            return;
        };
        self.activate(Hit::Group(
            (group + if reverse { count - 1 } else { 1 }) % count,
        ));
    }

    fn button(&self, c: &mut Canvas<'_>, rect: Rect, hit: Hit, label: &str, selected: bool) {
        let Rect(x, y, w, h) = rect;
        let style = self.palette.button(
            selected,
            Interaction::resolve(true, self.hover == Some(hit), self.pressed == Some(hit)),
        );
        let base = if selected {
            style.top
        } else {
            self.palette.field
        };
        c.rect(x, y, w, h, Canvas::wash(base, style.wash));
        let compact = match hit {
            Hit::Copies(_, CopyPreset::FromHost) if w >= 140 => Some("Receive F3"),
            Hit::Copies(_, CopyPreset::BothWays) if w >= 140 => Some("Both ways F4"),
            Hit::View(_) if w >= 140 => Some("View Ctrl+↵"),
            _ => None,
        };
        c.button_text((x, y, w, h), label, compact, style.ink);
    }

    pub(super) fn draw_choices(&self, c: &mut Canvas<'_>, qualities: &[StreamQuality]) {
        let Mode::Choose(rows) = self.mode else {
            return;
        };
        let l = self.layout();
        let p = self.palette;
        let wide = self.width >= 610;
        let compact = l.row == 54;
        if self.grouped() {
            for (index, label, left) in self.shortcut_buttons() {
                self.button(c, Rect(left, 16, 148, 40), Hit::Open(index), label, false);
            }
        }
        let search = if let Some(hub) = &self.hub {
            let checking = hub.checks.checking_relays();
            let label = match (self.width >= 490, checking) {
                (true, true) => "Checking…",
                (true, false) => "Check status   F5",
                (false, true) => "Wait…",
                (false, false) => "Check  F5",
            };
            if hub.computers.is_empty() {
                self.button(c, l.check(), Hit::Guide, "Help   F1", false);
            } else {
                self.button(c, l.check(), Hit::Check, label, false);
            }
            let labels = [
                format!("Saved   {}", hub.counts[0]),
                format!("Recent   {}", hub.counts[1]),
                format!("Tools   {}", rows.len() - hub.computers.len()),
            ];
            for (i, label) in labels.iter().enumerate() {
                self.button(
                    c,
                    l.group(i),
                    Hit::Group(i),
                    label,
                    self.typed.is_empty() && hub.group == i,
                );
            }
            let summary = hub.status_counts().filter(|_| l.status(0).is_some());
            if let Some(counts) = summary {
                let query = self.typed.to_lowercase();
                for (i, &(label, token)) in FILTERS.iter().enumerate() {
                    let Some(rect) = l.status(i) else {
                        break;
                    };
                    let active = query
                        .split_whitespace()
                        .map(Term::parse)
                        .any(|t| t == Term::parse(token));
                    self.button(
                        c,
                        rect,
                        Hit::Status(i),
                        &format!("{label}  {}", counts[i]),
                        active,
                    );
                }
            }
            if self.width >= 800 && summary.is_none() {
                let info = if !self.typed.is_empty() {
                    "Esc   Clear search"
                } else if hub.group == 2 {
                    "Ctrl+J   Set up"
                } else {
                    "← →   Image quality"
                };
                c.text(
                    self.width - l.pad - 148,
                    l.top - 38,
                    info,
                    13.,
                    p.muted_ink,
                    148,
                );
            }
            l.search(false)
        } else if let Some(devices) = &self.devices {
            for (i, &(label, short)) in DEVICE_GROUPS.iter().enumerate() {
                let rect = l.device_group(i);
                self.button(
                    c,
                    rect,
                    Hit::Group(i),
                    if rect.2 < 105 { short } else { label },
                    devices.group == i,
                );
            }
            l.search(true)
        } else {
            Rect(PAD, 76, self.width - PAD * 2, 40)
        };
        let Rect(sx, sy, sw, sh) = search;
        c.rect(sx, sy, sw, sh, p.field);
        let (x, y, mut width) = (sx + 12, sy + (sh - 20) / 2, sw - 44);
        if self.grouped() && (!self.typed.is_empty() || self.matches.len() > self.visible()) {
            // The footer can be entirely occupied by actions. Keep position
            // feedback next to the search even on one-row displays.
            let count = self.matches.len();
            let position = if self.selected < count {
                format!("{} / {count}", self.selected + 1)
            } else if count == 0 {
                "0 results".into()
            } else {
                format!("– / {count}")
            };
            let space = (sw / 3).min(94);
            if !c.hint(&[&position], 14., space).is_empty() {
                width -= space + 8;
                c.text(x + width + 6, y + 2, &position, 14., p.muted_ink, space);
            }
        }
        if let Some(error) = &self.quality_error {
            c.text(x, y, error, 16., p.ink, width);
        } else if self.typed.is_empty() {
            let choices: &[&str] = match &self.hub {
                Some(hub) if hub.computers.is_empty() => &["Search tools", "Search"],
                Some(_) => &[
                    "Search  ·  is:ready  is:busy  is:online  is:offline  is:unknown  ·  via:relay  via:ssh  via:lan  ·  in:saved",
                    "Search  ·  is:online  is:offline  is:unknown  ·  via:relay  via:ssh  in:saved",
                    "Search  ·  is:online  via:relay  via:ssh  in:saved",
                    "Search  ·  is:online  via:ssh",
                    "Search  ·  via:relay",
                    "Search",
                ],
                None if self.devices.is_some() => &[
                    "Search by name, connection or permissions",
                    "Search devices and tools",
                    "Search",
                ],
                None => &["Search"],
            };
            let hint = c.hint(choices, 16., width);
            c.text(x, y, hint, 16., p.muted_ink, width);
        } else {
            c.search_text(x, y, &self.typed, 16., p.ink, width);
        }
        if self.grouped() && !self.typed.is_empty() {
            self.button(c, l.clear(self.devices.is_some()), Hit::Clear, "×", false);
        }
        for (slot, &index) in self
            .matches
            .iter()
            .skip(self.first)
            .take(self.visible())
            .enumerate()
        {
            let y = l.top + slot * l.row;
            let selected = self.first + slot == self.selected;
            let active = self.row_hit(index);
            let style = p.button(
                selected,
                Interaction::resolve(
                    true,
                    self.hover == Some(active),
                    self.pressed == Some(active),
                ),
            );
            if selected || style.wash.is_some() {
                c.rect(
                    l.pad,
                    y,
                    self.width - l.pad * 2,
                    l.row - 6,
                    Canvas::wash(if selected { style.top } else { p.panel }, style.wash),
                );
            }
            let ink = style.ink;
            let subdued = if selected { ink } else { p.muted_ink };
            let x = l.pad + 12;
            let mut right = self.width - l.pad - 10;
            let mut name_inset = 0;
            let offset = if compact { 3 } else { 7 };
            let mut fields = rows[index].split("  |  ");
            let mut name = fields.next().unwrap_or_default();
            let mut detail = fields.collect::<Vec<_>>().join(" · ");
            if let Some(hub) = self.hub.as_ref()
                && let Some(computer) = hub.computers.get(index)
            {
                name = &computer.name;
                let label = match qualities[index] {
                    StreamQuality::Auto => "Auto",
                    StreamQuality::Economy => "720p",
                    StreamQuality::Balanced => "1080p",
                    StreamQuality::High => "1440p",
                    StreamQuality::Native => "Native",
                };
                let column = l.quality(y);
                if let Some(rect) = column {
                    let Rect(qx, qy, qw, qh) = rect;
                    let focused = matches!(self.hover, Some(Hit::Quality(i, _)) if i == index);
                    c.rect(
                        qx,
                        qy,
                        qw,
                        qh,
                        Canvas::wash(p.field, focused.then_some(p.hover)),
                    );
                    c.text(qx + 9, qy + 6, "‹", 18., p.ink, 14);
                    c.text(qx + 28, qy + 8, label, 15., p.ink, qw - 46);
                    c.text(qx + qw - 17, qy + 6, "›", 18., p.ink, 14);
                    right = qx - 12;
                }
                let (status, latency) = hub.checks.label(index, computer.is_relay);
                let mut status = status.to_string();
                if let Some(ms) = latency.filter(|_| self.width >= 530) {
                    if computer.is_relay && hub.checks.registration(index).is_some() {
                        status.push_str(&format!(" · relay {ms} ms"));
                    } else {
                        status.push_str(&format!(" · {ms} ms"));
                    }
                }
                if self.width >= 660 {
                    let status_x = right - 195;
                    c.text(status_x, y + (l.row - 26) / 2, &status, 16., ink, 195);
                    right = status_x - 14;
                    detail = computer.detail.clone();
                } else {
                    // Reserve the first line for identity and status so access
                    // settings and the route stay readable on compact screens.
                    name_inset = if self.width < 530 { 120 } else { 152 };
                    c.text(
                        right - name_inset + 8,
                        y + offset + 2,
                        &status,
                        14.,
                        ink,
                        name_inset - 8,
                    );
                    detail = if column.is_none() {
                        format!("{label} · {}", computer.detail)
                    } else {
                        computer.detail.clone()
                    };
                }
            }
            c.text(
                x,
                y + offset,
                name,
                if compact { 17. } else { 20. },
                ink,
                right - x - name_inset,
            );
            if !detail.is_empty() {
                let (dy, size) = if compact { (23, 14.) } else { (26, 16.) };
                c.text(x, y + offset + dy, &detail, size, subdued, right - x);
            }
        }
        if self.matches.is_empty() {
            let msg = if let Some(hub) = &self.hub
                && hub.status_filter
            {
                if hub.checks.checking_relays() {
                    "Checking saved relay IDs…"
                } else {
                    "No matches · F5 checks saved relay IDs"
                }
            } else if !self.typed.is_empty() {
                "No matches"
            } else if let Some(devices) = &self.devices {
                match devices.group {
                    1 => "No saved computers · Ctrl+N to add",
                    2 => "No paired browsers · Ctrl+P to pair",
                    _ => "No wake targets · Add one in Tools",
                }
            } else if self.hub.as_ref().is_some_and(|h| h.group == 0) {
                "No saved computers · Ctrl+J to set up"
            } else {
                "No recent computers"
            };
            c.text(
                l.pad + 8,
                l.top + 14,
                msg,
                15.,
                p.muted_ink,
                self.width - l.pad * 2 - 16,
            );
        }
        let y = self.height - l.foot / 2 - 9;
        let mut limit = self.width - l.pad;
        if let Some(index) = self.selected_saved() {
            self.button(
                c,
                l.footer(0),
                Hit::Open(index),
                if wide { "Connect   ↵" } else { "Connect" },
                true,
            );
            self.button(
                c,
                l.footer(1),
                Hit::View(index),
                if wide {
                    "View only  Ctrl+↵"
                } else {
                    "View only"
                },
                false,
            );
            self.button(
                c,
                l.footer(2),
                Hit::Options(index),
                if wide { "Options   F2" } else { "Options" },
                false,
            );
            limit = l.footer(2).0;
            for (rect, preset) in l.copy_buttons() {
                let label = match (preset, wide) {
                    (CopyPreset::FromHost, true) => "Receive copies  F3",
                    (CopyPreset::FromHost, false) => "Receive",
                    (CopyPreset::BothWays, true) => "Copy both ways F4",
                    (CopyPreset::BothWays, false) => "Both ways",
                };
                self.button(c, rect, Hit::Copies(index, preset), label, false);
                limit = rect.0;
            }
            limit = limit.saturating_sub(6);
        }
        if self.grouped() {
            let hints: &[&str] = if !self.matches.is_empty() && self.selected >= self.matches.len()
            {
                &[
                    "↑ ↓  Choose a computer    Esc  Clear",
                    "↑ ↓  Choose    Esc  Clear",
                ]
            } else if !self.typed.is_empty() {
                &[
                    "↑ ↓  Navigate     Tab  Switch list     Esc  Clear search",
                    "Tab  Next    Esc  Clear",
                    "Esc  Clear",
                ]
            } else if self.devices.is_some() {
                &[
                    "Enter  Open     Tab  Switch category     Esc  Close",
                    "Enter  Open    Tab  Next    Esc  Close",
                ]
            } else if self.selected_saved().is_some() {
                &[
                    "Tab  Switch list     F1  Help     Esc  Close",
                    "Tab  Next    Esc  Close",
                    "Esc  Close",
                ]
            } else {
                &[
                    "Enter  Open     Tab  Switch list     F1  Help     Esc  Close",
                    "Enter  Open    Tab  Next    Esc  Close",
                ]
            };
            let width = limit.saturating_sub(l.pad);
            let hint = c.hint(hints, 15., width);
            c.text(l.pad, y, hint, 15., p.muted_ink, width);
            return;
        }
        let mut hint = String::new();
        if self.matches.len() > self.visible() && limit >= l.pad + 250 {
            hint = format!(
                "{}–{} / {}     ",
                self.first + 1,
                self.first + self.visible(),
                self.matches.len()
            );
        }
        hint.push_str("↑ ↓  Navigate    Enter  Select    Esc  Close");
        c.text(
            l.pad,
            y,
            &hint,
            15.,
            p.muted_ink,
            limit.saturating_sub(l.pad),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn computer(saved: bool, is_relay: bool, probe: ProbeTarget) -> Computer {
        Computer {
            name: "SSH LAN Relay".into(),
            detail: "studio".into(),
            saved,
            is_relay,
            probe,
            relay: None,
        }
    }

    #[test]
    fn device_categories_filter_original_indices_and_match_words_in_any_order() {
        let rows = [
            "Computer · Browser  |  桌面 SSH",
            "Computer · Wake  |  LAN",
            "Browser · 桌面  |  View only",
            "Wake · Browser  |  Via 192.0.2.1",
            "Add a wake target…",
        ]
        .map(String::from);
        let mut devices = Devices::new([2, 3, 4], rows.len());
        assert_eq!(devices.matches(&rows, "browser"), [0, 2, 3]);
        assert_eq!(devices.matches(&rows, "ssh    桌面"), [0]);
        for (group, indices) in [[0, 1].as_slice(), &[2], &[3], &[4]]
            .into_iter()
            .enumerate()
        {
            devices.group = group + 1;
            assert_eq!(devices.matches(&rows, "  "), indices);
        }
        devices.group = 2;
        assert_eq!(devices.matches(&rows, "only 桌面"), [2]);
        assert!(devices.matches(&rows, "ssh").is_empty());
        let mut empty = Devices::new([0, 0, 0], 1);
        for group in 1..=3 {
            empty.group = group;
            assert!(empty.matches(&rows[..1], "").is_empty());
        }
    }

    #[test]
    fn filtered_page_keeps_highlight_in_place_and_clamps_at_list_edges() {
        assert_eq!(first_after_filter(20, 22, 24, 40, 6), 22);
        assert_eq!(first_after_filter(20, 22, 19, 40, 6), 17);
        assert_eq!(first_after_filter(20, 22, 18, 19, 6), 13);
        assert_eq!(first_after_filter(20, 22, 0, 0, 1), 0);
        assert_eq!(first_after_filter(20, 22, 2, 3, 1), 2);
        // No selection while a background check is pending.
        assert_eq!(first_after_filter(20, 22, 35, 35, 6), 20);
    }

    #[test]
    fn route_and_group_filters_use_identity_even_for_recent_or_misleading_names() {
        let relay = computer(false, true, ProbeTarget::Direct("localhost:1234".into()));
        let lan = computer(true, false, ProbeTarget::Direct("localhost:1234".into()));
        let ssh = computer(true, false, ProbeTarget::Ssh("localhost".into()));
        let matches = |query: &str, target: Option<&Computer>| {
            query
                .to_lowercase()
                .split_whitespace()
                .map(Term::parse)
                .all(|term| term.matches("ssh lan relay studio", target, None))
        };
        assert!(matches("IN:recent via:relay studio", Some(&relay)));
        assert!(!matches("via:lan", Some(&relay)));
        assert!(!matches("is:unknown", Some(&relay)));
        assert!(matches("分组：已保存 方式：局域网 is:unknown", Some(&lan)));
        assert!(!matches("via:ssh", Some(&lan)));
        assert!(matches("via:ssh in:saved", Some(&ssh)));
        assert!(!matches("via:relay", Some(&ssh)));
        assert!(matches("in:tools relay", None));
        assert!(!matches("in:tools", Some(&relay)));
        assert!(!matches("via:relay", None));
        assert!(!matches("is:unknown", None));
        assert_eq!(Term::parse("via:other"), Term::Word("via:other"));
    }

    #[test]
    fn status_search_matches_only_confirmed_states_and_combines_words() {
        let relay = computer(true, true, ProbeTarget::Direct("localhost:1234".into()));
        let example = "studio desk   |   relay · clipboard on · desk@localhost";
        let matches = |query: &str, status| {
            query
                .to_lowercase()
                .split_whitespace()
                .map(Term::parse)
                .all(|term| term.matches(example, Some(&relay), status))
        };
        assert!(matches(
            "CLIPBOARD   is:online Studio via:relay in:saved",
            Some(Registration::Ready)
        ));
        assert!(matches("状态：在线 desk relay", Some(Registration::Online)));
        assert!(matches("is:离线 desk", Some(Registration::Offline)));
        assert!(matches("is:online is:ready", Some(Registration::Ready)));
        assert!(matches("状态：可用", Some(Registration::Ready)));
        assert!(matches("is:online is:busy", Some(Registration::Busy)));
        assert!(matches("状态：使用中", Some(Registration::Busy)));
        assert!(!matches("is:ready", Some(Registration::Busy)));
        assert!(!matches("is:ready", Some(Registration::Online)));
        assert!(!matches("is:busy", Some(Registration::Online)));
        assert!(matches("状态：未知", None));
        assert!(!matches("is:offline", None));
        assert!(!matches("is:online", None));
        assert!(!matches("is:unknown", Some(Registration::Offline)));
        assert!(!matches("is:online is:offline", Some(Registration::Online)));
        assert!(!matches("is:online laptop", Some(Registration::Ready)));
        assert_eq!(Term::parse("desk:4922"), Term::Word("desk:4922"));
    }

    #[test]
    fn status_buttons_toggle_only_recognized_presence_terms() {
        assert_eq!(
            toggle_status("Desk via:relay 状态：在线", "is:online"),
            "Desk via:relay"
        );
        assert_eq!(
            toggle_status("IS:BUSY Office in:saved", "is:offline"),
            "Office in:saved is:offline"
        );
        assert_eq!(
            toggle_status("is:custom", "is:unknown"),
            "is:custom is:unknown"
        );
        assert_eq!(toggle_status(" ", "is:online"), "is:online");
        assert_eq!(
            toggle_status("工作室 状态：使用中", "is:ready"),
            "工作室 is:ready"
        );
        assert_eq!(
            toggle_status("状态：就绪 via:relay", "is:ready"),
            "via:relay"
        );
    }

    #[test]
    fn status_buttons_keep_legacy_online_distinct_from_occupancy() {
        let saved = computer(true, true, ProbeTarget::Direct("localhost:1234".into()));
        let matches = |state| {
            FILTERS.map(|(_, token)| Term::parse(token).matches("", Some(&saved), Some(state)))
        };
        assert_eq!(
            matches(Registration::Online),
            [true, false, false, false, false]
        );
        assert_eq!(
            matches(Registration::Ready),
            [true, false, false, true, false]
        );
        assert_eq!(
            matches(Registration::Busy),
            [true, false, false, false, true]
        );
        assert_eq!(
            matches(Registration::Checking),
            [false, false, true, false, false]
        );
        assert_eq!(
            matches(Registration::Offline),
            [false, true, false, false, false]
        );
        let layout = Layout::new(1040, 690, true);
        assert!(layout.status(0).unwrap().contains(550, 161));
        assert!(layout.status(1).unwrap().contains(670, 161));
        assert!(layout.status(4).is_some());
        assert!(Layout::new(900, 690, true).status(3).is_none());
    }

    #[test]
    fn device_groups_and_search_clear_fit_at_every_supported_width() {
        for width in 320..=1040 {
            for height in [240, 355, 690] {
                let l = Layout::new(width, height, true);
                let search = l.search(true);
                let clear = l.clear(true);
                assert!(search.contains(clear.0, clear.1));
                assert_eq!(clear.0 + clear.2, width - l.pad);
                let mut left = l.pad;
                for i in 0..DEVICE_GROUPS.len() {
                    let Rect(x, y, w, h) = l.device_group(i);
                    assert!(x >= left && x + w <= width - l.pad);
                    assert!(y >= search.1 + search.3 && y + h <= l.top);
                    left = x + w;
                }
            }
        }
    }

    #[test]
    fn async_status_filter_never_hands_a_disappearing_target_to_another_computer() {
        let mut waiting = None;
        // Entering a filter before the first F5 check has not selected a
        // matching row yet. Allow the first result to take focus.
        assert_eq!(selection_after_filter(Some(3), &mut waiting, &[], false), 0);
        assert_eq!(selection_after_filter(None, &mut waiting, &[7], true), 0);
        let mut previous = Some(7);
        for (rows, expected) in [
            (&[2, 7, 8][..], Some(7)),
            (&[7, 8], Some(7)),
            (&[], None),
            (&[8], None),
            (&[3, 7, 8], Some(7)),
            (&[3, 8], None),
        ] {
            let selected = selection_after_filter(previous, &mut waiting, rows, true);
            previous = rows.get(selected).copied();
            assert_eq!(previous, expected);
        }
        // A deliberate selection wins even if the previously held row returns.
        assert_eq!(
            selection_after_filter(Some(8), &mut waiting, &[3, 7, 8], true),
            2
        );
        assert_eq!(waiting, None);
        assert_eq!(
            selection_after_filter(Some(8), &mut waiting, &[3], false),
            0
        );
    }

    #[test]
    fn compact_and_full_size_controls_fit_without_overlapping() {
        for width in [
            320, 407, 408, 420, 505, 506, 529, 530, 609, 610, 639, 640, 700, 787, 788, 879, 880,
            1040,
        ] {
            for height in [240, 354, 355, 416, 690] {
                let l = Layout::new(width, height, true);
                let mut controls = vec![l.search(false), l.check()];
                controls.extend(l.copy_buttons().map(|(rect, _)| rect));
                for i in 0..3 {
                    controls.extend([l.group(i), l.footer(i)]);
                }
                controls.extend((0..FILTERS.len()).filter_map(|i| l.status(i)));
                for row in 0..l.visible() {
                    controls.push(Rect(
                        l.pad,
                        l.top + row * l.row,
                        width - l.pad * 2,
                        l.row - 6,
                    ));
                }
                for (i, &Rect(x, y, w, h)) in controls.iter().enumerate() {
                    assert!(x + w <= width && y + h <= height);
                    for &Rect(a, b, u, v) in &controls[..i] {
                        assert!(x >= a + u || a >= x + w || y >= b + v || b >= y + h);
                    }
                }
            }
        }
    }
}
