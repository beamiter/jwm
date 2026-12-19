//! Interaction and layout of the native X11 computer chooser. All network
//! updates are applied on this thread without retargeting a selection.
use super::{Answer, Canvas, Dialog, FOOT, Interaction, Mode, PAD, ROW, StreamQuality, TOP};
use crate::checks::{Checks, Computer};
use jwm::remote::RemoteResult;
use jwm::remote::peer_probe::ProbeTarget;
use nix::poll::{PollFd, PollFlags, poll};
use std::os::fd::AsFd;
use x11rb::connection::Connection;
use x11rb::protocol::Event;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Hit {
    Open(usize),
    Select(usize),
    Quality(usize, isize),
    View(usize),
    Options(usize),
    Group(usize),
    Clear,
    Check,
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
    pub(super) last_click: Option<(usize, u32, i16, i16)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Term<'a> {
    Word(&'a str),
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

impl<'a> Term<'a> {
    fn parse(word: &'a str) -> Self {
        match word.split_once([':', '：']) {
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

    fn matches(self, text: &str, computer: Option<&Computer>, online: Option<bool>) -> bool {
        match self {
            Self::Word(word) => text.contains(word),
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
    pub(super) fn new(computers: Vec<Computer>) -> Self {
        let saved = computers.iter().filter(|c| c.saved).count();
        let counts = [saved, computers.len() - saved];
        let group = if saved > 0 {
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

    fn matches(&mut self, rows: &[String], query: &str) -> Vec<usize> {
        let terms: Vec<_> = query.split_whitespace().map(Term::parse).collect();
        self.status_filter = terms
            .iter()
            .any(|t| matches!(t, Term::Online | Term::Offline | Term::Unknown));
        (0..rows.len())
            .filter(|&index| {
                if terms.is_empty() {
                    return self.includes(index);
                }
                let computer = self.computers.get(index);
                let online = computer.and_then(|_| self.checks.online(index));
                let row = rows[index].to_lowercase();
                terms
                    .iter()
                    .all(|term| term.matches(&row, computer, online))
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

impl Layout {
    fn new(width: usize, height: usize, hub: bool) -> Self {
        let compact = height < 355;
        let (top, row, foot) = match (hub, compact) {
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
            pad: if hub && width < 600 { 12 } else { PAD },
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
    fn search(&self) -> Rect {
        let Rect(left, y, _, height) = self.check();
        Rect(self.pad, y, left - self.pad - 10, height)
    }
    fn clear(&self) -> Rect {
        let Rect(x, y, w, h) = self.search();
        Rect(x + w - 30, y, 30, h)
    }
    fn group(&self, index: usize) -> Rect {
        let width = ((self.width - 2 * self.pad - 12) / 3).min(146);
        let h = if self.top < 150 { 29 } else { 36 };
        Rect(self.pad + index * (width + 6), self.top - h - 10, width, h)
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
    pub(super) fn filter_hub(&mut self, background: bool) {
        let (Some(hub), Mode::Choose(rows)) = (&mut self.hub, &self.mode) else {
            return;
        };
        if background && !hub.status_filter {
            return;
        }
        let next = hub.matches(rows, &self.typed.to_lowercase());
        if background && next == self.matches {
            return;
        }
        self.pressed = None;
        self.hover = None;
        hub.last_click = None;
        self.selected = selection_after_filter(
            self.matches.get(self.selected).copied(),
            &mut hub.waiting_for,
            &next,
            background,
        );
        self.matches = next;
        self.first = 0;
        if self.selected < self.matches.len() {
            self.move_selection(0);
        }
    }

    fn layout(&self) -> Layout {
        Layout::new(self.width, self.height, self.hub.is_some())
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

    pub(super) fn next_event(&mut self, qualities: &[StreamQuality]) -> RemoteResult<Event> {
        while let Some(hub) = self.hub.as_mut() {
            let dirty = hub.checks.update();
            let pending = hub.checks.pending();
            if dirty {
                self.filter_hub(true);
                self.draw(qualities)?;
            }
            if !pending {
                break;
            }
            if let Some(event) = self.conn.poll_for_event()? {
                return Ok(event);
            }
            let mut fds = [PollFd::new(self.conn.stream().as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, 50u16) {
                Ok(_) | Err(nix::errno::Errno::EINTR) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(self.conn.wait_for_event()?)
    }

    pub(super) fn hit(&self, x: i16, y: i16) -> Option<Hit> {
        let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
        let l = self.layout();
        if !matches!(self.mode, Mode::Choose(_)) {
            let top = self.height - FOOT + 4;
            if matches!(self.mode, Mode::Notice(_)) {
                return Rect(PAD, top, self.width - PAD * 2, 38)
                    .contains(x, y)
                    .then_some(Hit::Accept);
            }
            let width = self.width / 2 - PAD - 8;
            if Rect(PAD, top, width, 38).contains(x, y) {
                return Some(Hit::Cancel);
            }
            return Rect(self.width / 2 + 8, top, width, 38)
                .contains(x, y)
                .then_some(Hit::Accept);
        }
        if self.hub.is_some() {
            for (index, _, left) in self.shortcut_buttons() {
                if Rect(left, 16, 148, 40).contains(x, y) {
                    return Some(Hit::Open(index));
                }
            }
            if l.check().contains(x, y) {
                return Some(Hit::Check);
            }
            if !self.typed.is_empty() && l.clear().contains(x, y) {
                return Some(Hit::Clear);
            }
            for index in 0..3 {
                if l.group(index).contains(x, y) {
                    return Some(Hit::Group(index));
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
            Hit::Select(index) | Hit::Quality(index, _) => {
                self.selected = self.matches.iter().position(|&i| i == index)?;
                if let Hit::Quality(_, step) = hit {
                    return Some(Answer::Quality(index, step));
                }
            }
            Hit::Check => {
                let hub = self.hub.as_mut()?;
                hub.checks.refresh(&hub.computers, true);
                self.filter_hub(true);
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
        if let Some(hub) = &self.hub {
            self.activate(Hit::Group((hub.group + if reverse { 2 } else { 1 }) % 3));
        }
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
        c.text(x + 10, y + (h - 18) / 2, label, 16., style.ink, w - 16);
    }

    pub(super) fn draw_choices(&self, c: &mut Canvas<'_>, qualities: &[StreamQuality]) {
        let Mode::Choose(rows) = self.mode else {
            return;
        };
        let l = self.layout();
        let p = self.palette;
        let wide = self.width >= 610;
        let compact = l.row == 54;
        let search = if let Some(hub) = &self.hub {
            for (index, label, left) in self.shortcut_buttons() {
                self.button(c, Rect(left, 16, 148, 40), Hit::Open(index), label, false);
            }
            let checking = hub.checks.checking_relays();
            let label = match (self.width >= 490, checking) {
                (true, true) => "Checking…",
                (true, false) => "Check status   F5",
                (false, true) => "Wait…",
                (false, false) => "Check  F5",
            };
            self.button(c, l.check(), Hit::Check, label, false);
            let labels = [
                format!("Saved   {}", hub.counts[0]),
                format!("Recent   {}", hub.counts[1]),
                "Tools".to_string(),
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
            if self.width >= 800 {
                let info = if !self.typed.is_empty() {
                    format!("{} results", self.matches.len())
                } else if hub.group == 2 {
                    "Connection tools".into()
                } else {
                    "← →   Image quality".into()
                };
                c.text(
                    self.width - l.pad - 148,
                    l.top - 38,
                    &info,
                    13.,
                    p.muted_ink,
                    148,
                );
            }
            l.search()
        } else {
            Rect(PAD, 76, self.width - PAD * 2, 40)
        };
        let Rect(sx, sy, sw, sh) = search;
        c.rect(sx, sy, sw, sh, p.field);
        let hint = match (self.hub.is_some(), sw) {
            (true, 740..) => {
                "Search  ·  is:online  is:offline  is:unknown  ·  via:relay  via:ssh  via:lan  ·  in:saved"
            }
            (true, 540..) => "Search  ·  is:online  is:offline  is:unknown  ·  via:relay  in:saved",
            (true, 380..) => "Search  ·  is:online  via:relay  in:saved",
            (true, 248..) => "Search  ·  is:online  via:ssh",
            (true, _) => "Search  ·  via:relay",
            _ => "Search",
        };
        let (x, y, width) = (sx + 12, sy + (sh - 20) / 2, sw - 44);
        if let Some(error) = &self.quality_error {
            c.text(x, y, error, 16., p.ink, width);
        } else if self.typed.is_empty() {
            c.text(x, y, hint, 16., p.muted_ink, width);
        } else if self.hub.is_some() {
            c.search_text(x, y, &self.typed, 16., p.ink, width);
        } else {
            c.text(x, y, &self.typed, 16., p.ink, width);
        }
        if self.hub.is_some() && !self.typed.is_empty() {
            c.text(l.clear().0 + 6, sy + (sh - 20) / 2, "×", 18., p.ink, 20);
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
                if let Some(ms) = latency {
                    if computer.is_relay && status == "Online" {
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
                } else if column.is_none() {
                    // Left/Right still edits the preset when the arrows do not fit.
                    detail = format!("{label} · {status} · {}", computer.detail);
                } else {
                    detail = format!("{status} · {}", computer.detail);
                }
            }
            let offset = if compact { 3 } else { 7 };
            c.text(
                x,
                y + offset,
                name,
                if compact { 17. } else { 20. },
                ink,
                right - x,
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
            } else if self.hub.as_ref().is_some_and(|h| h.group == 0) {
                "No saved connections · open Tools to add one"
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
        let mut footer = "↑ ↓  Navigate    Enter  Select    Esc  Close";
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
            footer = if self.width >= 880 {
                "Double-click to connect     Tab  Switch list     Esc  Close"
            } else if self.width >= 720 {
                "Tab  Switch list     Esc  Close"
            } else if self.width >= 472 {
                "Esc  Close"
            } else {
                ""
            };
            limit = l.footer(2).0 - 6;
        } else if !self.matches.is_empty() && self.selected >= self.matches.len() {
            footer = "↑ ↓  Choose a computer    Esc  Clear";
        } else if self.hub.is_some() {
            footer = if wide {
                "Enter  Open     Tab  Switch list     Esc  Close"
            } else {
                "Enter  Open    Tab  Next    Esc  Close"
            };
        }
        c.text(
            l.pad,
            y,
            footer,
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
        let matches = |query: &str, online| {
            query
                .to_lowercase()
                .split_whitespace()
                .map(Term::parse)
                .all(|term| term.matches(example, Some(&relay), online))
        };
        assert!(matches(
            "CLIPBOARD   is:online Studio via:relay in:saved",
            Some(true)
        ));
        assert!(matches("状态：在线 desk relay", Some(true)));
        assert!(matches("is:离线 desk", Some(false)));
        assert!(matches("状态：未知", None));
        assert!(!matches("is:offline", None));
        assert!(!matches("is:online", None));
        assert!(!matches("is:unknown", Some(false)));
        assert!(!matches("is:online is:offline", Some(true)));
        assert!(!matches("is:online laptop", Some(true)));
        assert_eq!(Term::parse("desk:4922"), Term::Word("desk:4922"));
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
        for width in [320, 420, 529, 530, 609, 610, 700, 1040] {
            for height in [240, 354, 355, 416, 690] {
                let l = Layout::new(width, height, true);
                let mut controls = vec![l.search(), l.check()];
                for i in 0..3 {
                    controls.extend([l.group(i), l.footer(i)]);
                }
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
