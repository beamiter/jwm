//! Shared predicates for both ranked results and the live window pickers.
//! Evaluate these first so a window on the wrong screen needs no text work.
use super::super::search_terms::number;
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

// Only metadata accepts lists. Punctuation in a window title stays literal.
const SEPARATORS: [char; 3] = [',', '，', '、'];

#[derive(Debug)]
pub(super) struct Condition {
    choices: smallvec::SmallVec<[Choice; 2]>,
    required: bool,
}

#[derive(Debug, Clone, Copy)]
enum Choice {
    Tags(u32),
    Screen(i32),
    OnSelectedScreen(bool),
    Visible(bool),
    Minimized,
    Sticky,
    Flag(WindowFlags, bool),
}

// Keep the values offered while typing and the executable predicates
// together. Resolve the name (and any negation) once, before visiting clients.
const STATES: &[(&str, &str, Choice)] = {
    use Choice::{Flag, Minimized, Sticky, Visible};
    &[
        ("floating", "浮动", Flag(WindowFlags::FLOATING, true)),
        ("tiled", "平铺", Flag(WindowFlags::FLOATING, false)),
        ("urgent", "紧急", Flag(WindowFlags::URGENT, true)),
        ("visible", "可见", Visible(true)),
        ("hidden", "隐藏", Visible(false)),
        ("minimized", "最小化", Minimized),
        ("maximized", "最大化", Flag(WindowFlags::MAXIMIZED, true)),
        ("fullscreen", "全屏", Flag(WindowFlags::FULLSCREEN, true)),
        ("pip", "画中画", Flag(WindowFlags::PIP, true)),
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
    // Keep complete choices when suggesting the rest of a list. Never
    // copy an invalid prefix into an example the user might try.
    let (complete, partial) = match term.value.rsplit_once(SEPARATORS) {
        Some((head, tail))
            if Condition::parse(WindowTerm {
                value: head,
                ..term
            })
            .is_some() =>
        {
            (&term.value[..term.value.len() - tail.len()], tail)
        }
        _ => ("", term.value),
    };
    let used = |name| complete.split(SEPARATORS).any(|v| v == name);
    let all_used = names.clone().all(used);
    let names = names.filter(|&name| all_used || !used(name));
    let prefix = if names.clone().any(|name| name.starts_with(partial)) {
        partial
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
        hint.push_str(complete);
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
            ["1", "2", "3"].into_iter(),
        )),
        _ => None,
    }
}

impl Choice {
    fn parse(field: WindowField, value: &str) -> Option<Self> {
        Some(match field {
            WindowField::Tag => {
                let n = number(value).filter(|n| (1..=31).contains(n))?;
                Self::Tags(1 << (n - 1))
            }
            WindowField::Screen => match value {
                "current" | "当前" => Self::OnSelectedScreen(true),
                "other" | "其他" => Self::OnSelectedScreen(false),
                _ => Self::Screen(i32::try_from(number(value)?).ok()?),
            },
            WindowField::State => {
                let value = match value {
                    "minimised" => "minimized",
                    "maximised" => "maximized",
                    "黏滞" => "粘滞",
                    other => other,
                };
                let &(_, _, choice) = STATES
                    .iter()
                    .find(|&&(en, zh, _)| value == en || value == zh)?;
                choice
            }
            _ => return None,
        })
    }

    fn matches(self, location: Location) -> bool {
        match self {
            Self::Tags(mask) => location.tag_mask & mask != 0,
            Self::Screen(number) => location.monitor == number,
            Self::OnSelectedScreen(here) => location.on_selected_monitor == here,
            Self::Visible(visible) => location.visible == visible,
            Self::Minimized => location.minimized,
            Self::Sticky => location.sticky,
            Self::Flag(flag, required) => location.flags.contains(flag) == required,
        }
    }
}

impl Condition {
    pub(super) fn parse(term: WindowTerm<'_>) -> Option<Self> {
        let field = term.field?;
        let mut choices = smallvec::SmallVec::new();
        // Validate the entire list before it becomes actionable, including
        // under negation. Fold tag alternatives into one membership test.
        for value in term.value.split(SEPARATORS) {
            let choice = Choice::parse(field, value)?;
            if let ([Choice::Tags(mask)], Choice::Tags(bit)) = (choices.as_mut_slice(), choice) {
                *mask |= bit;
            } else {
                choices.push(choice);
            }
        }
        Some(Self {
            choices,
            required: !term.excluded,
        })
    }

    pub(super) fn requested_tags(&self) -> u32 {
        match self.choices.as_slice() {
            [Choice::Tags(mask)] if self.required => *mask,
            _ => 0,
        }
    }

    pub(super) fn matches(&self, location: Location) -> bool {
        self.choices.iter().any(|choice| choice.matches(location)) == self.required
    }
}
