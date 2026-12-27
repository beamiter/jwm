//! Shared predicates for both ranked results and the live window pickers.
//! Evaluate these first so a window on the wrong screen needs no text work.
use super::{WindowField, WindowTerm};
use crate::core::models::{ClientKey, ClientState, WMClient};
use crate::jwm::Jwm;

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub(crate) struct WindowFlags: u8 {
        const FLOATING = 1 << 0;
        const FULLSCREEN = 1 << 1;
        const MAXIMIZED = 1 << 2;
        const PIP = 1 << 3;
        const URGENT = 1 << 4;
    }
}

impl From<&ClientState> for WindowFlags {
    fn from(state: &ClientState) -> Self {
        let mut flags = Self::empty();
        flags.set(Self::FLOATING, state.is_floating);
        flags.set(Self::FULLSCREEN, state.is_fullscreen);
        flags.set(Self::MAXIMIZED, state.is_maximize_realized());
        flags.set(Self::PIP, state.is_pip);
        flags.set(Self::URGENT, state.is_urgent || state.demands_attention);
        flags
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::jwm::features) struct Location {
    pub tag_mask: u32,
    pub monitor: i32,
    pub on_selected_monitor: bool,
    pub visible: bool,
    pub minimized: bool,
    pub sticky: bool,
    pub flags: WindowFlags,
}

impl Jwm {
    /// Membership and visibility always refer to the owning monitor. Screen
    /// searches mean the destination of a reveal, including parked scratchpads.
    pub(in crate::jwm::features) fn window_search_location(
        &self,
        key: ClientKey,
        client: &WMClient,
        all_tags: u32,
    ) -> Option<Location> {
        let owner = client.mon?;
        let monitor = self.state.monitors.get(owner)?;
        let state = &client.state;
        let destination = if state.is_hidden && self.scratchpads.values().any(|&k| k == key) {
            self.scratchpad_reveal_monitor(client.mon)
                .and_then(|k| self.state.monitors.get(k).map(|m| (k, m.num)))
        } else {
            None
        };
        let (target, number) = destination.unwrap_or((owner, monitor.num));
        Some(Location {
            tag_mask: if state.is_sticky {
                all_tags
            } else {
                state.tags & all_tags
            },
            monitor: number,
            on_selected_monitor: self.state.sel_mon == Some(target),
            visible: !state.is_hidden
                && (state.is_sticky || state.tags & monitor.get_active_tags() != 0),
            minimized: state.is_hidden,
            sticky: state.is_sticky,
            flags: WindowFlags::from(state),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Condition {
    Tag { bit: u32, required: bool },
    Screen { number: i32, required: bool },
    OnSelectedScreen(bool),
    Visible(bool),
    Minimized(bool),
    Sticky(bool),
    Flag(WindowFlags, bool),
}

// Keep the values offered while typing and the executable predicates
// together. Resolve the name (and any negation) once, before visiting clients.
type StateName = (&'static str, &'static str, fn(bool) -> Condition);
const STATES: &[StateName] = {
    use Condition::{Flag, Minimized, Sticky, Visible};
    &[
        ("floating", "浮动", |yes| Flag(WindowFlags::FLOATING, yes)),
        ("tiled", "平铺", |yes| Flag(WindowFlags::FLOATING, !yes)),
        ("urgent", "紧急", |yes| Flag(WindowFlags::URGENT, yes)),
        ("visible", "可见", Visible),
        ("hidden", "隐藏", |yes| Visible(!yes)),
        ("minimized", "最小化", Minimized),
        ("maximized", "最大化", |yes| {
            Flag(WindowFlags::MAXIMIZED, yes)
        }),
        ("fullscreen", "全屏", |yes| {
            Flag(WindowFlags::FULLSCREEN, yes)
        }),
        ("pip", "画中画", |yes| Flag(WindowFlags::PIP, yes)),
        ("sticky", "粘滞", Sticky),
    ]
};

/// Show complete alternatives even if only the first fits. A partial
/// exclusion should never be explained using a positive example.
fn examples(
    term: WindowTerm<'_>,
    field: &str,
    names: impl Iterator<Item = &'static str> + Clone,
) -> String {
    let prefix = if names.clone().any(|name| name.starts_with(term.value)) {
        term.value
    } else {
        ""
    };
    let mut hint = String::new();
    for name in names.filter(|name| name.starts_with(prefix)).take(4) {
        hint.push_str(if hint.is_empty() { "Try " } else { "   or " });
        if term.excluded {
            hint.push('-');
        }
        hint.push_str(field);
        hint.push_str(name);
    }
    hint.push_str("   Ctrl+U clear");
    hint
}

pub(super) fn hint(term: WindowTerm<'_>, chinese: bool) -> Option<String> {
    if Condition::parse(term).is_some() {
        return None;
    }
    let choose = |en, zh| if chinese { zh } else { en };
    match term.field? {
        WindowField::State => Some(examples(
            term,
            choose("is:", "状态："),
            STATES.iter().map(|&(en, zh, _)| choose(en, zh)),
        )),
        WindowField::Screen => Some(examples(
            term,
            choose("screen:", "屏幕："),
            [choose("current", "当前"), choose("other", "其他"), "0"].into_iter(),
        )),
        WindowField::Tag => Some(examples(
            term,
            choose("tag:", "工作区："),
            ["1"].into_iter(),
        )),
        _ => None,
    }
}

/// Accept ASCII and full-width decimal digits without changing literal titles.
fn number(value: &str) -> Option<u32> {
    value.chars().try_fold(0u32, |acc, ch| {
        let digit = match ch {
            '0'..='9' => ch as u32 - '0' as u32,
            '０'..='９' => ch as u32 - '０' as u32,
            _ => return None,
        };
        acc.checked_mul(10)?.checked_add(digit)
    })
}

impl Condition {
    pub(super) fn parse(term: WindowTerm<'_>) -> Option<Self> {
        let required = !term.excluded;
        // A bad value must fail even under negation. Otherwise releasing
        // Alt partway through "-is:minimized" could focus an unrelated row.
        Some(match term.field? {
            WindowField::Tag => {
                let n = number(term.value).filter(|n| (1..=31).contains(n))?;
                Self::Tag {
                    bit: 1 << (n - 1),
                    required,
                }
            }
            WindowField::Screen => match term.value {
                "current" | "当前" => Self::OnSelectedScreen(required),
                "other" | "其他" => Self::OnSelectedScreen(!required),
                _ => Self::Screen {
                    number: i32::try_from(number(term.value)?).ok()?,
                    required,
                },
            },
            WindowField::State => {
                let value = match term.value {
                    "minimised" => "minimized",
                    "maximised" => "maximized",
                    "黏滞" => "粘滞",
                    other => other,
                };
                let &(_, _, make) = STATES
                    .iter()
                    .find(|&&(en, zh, _)| value == en || value == zh)?;
                make(required)
            }
            _ => return None,
        })
    }

    pub(super) fn matches(self, location: Location) -> bool {
        match self {
            Self::Tag { bit, required } => (location.tag_mask & bit != 0) == required,
            Self::Screen { number, required } => (location.monitor == number) == required,
            Self::OnSelectedScreen(here) => location.on_selected_monitor == here,
            Self::Visible(visible) => location.visible == visible,
            Self::Minimized(minimized) => location.minimized == minimized,
            Self::Sticky(sticky) => location.sticky == sticky,
            Self::Flag(flag, required) => location.flags.contains(flag) == required,
        }
    }
}
