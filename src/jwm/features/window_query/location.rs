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
const RANGE_DASHES: [char; 2] = ['-', '－'];
const LAST_TAG: u32 = 31;

fn tag_number(value: &str) -> Option<u32> {
    number(value).filter(|n| (1..=LAST_TAG).contains(n))
}

/// A single tag or an inclusive range. Validate both shifts before computing
/// the interval, keeping construction independent of the number of tags.
fn tag_mask(value: &str) -> Option<u32> {
    let Some((start, end)) = value.split_once(RANGE_DASHES) else {
        return Some(1 << (tag_number(value)? - 1));
    };
    let first = tag_number(start)?;
    let last = tag_number(end).filter(|&last| last >= first)?;
    Some((1u32 << last) - (1u32 << (first - 1)))
}

#[derive(Debug)]
pub(super) struct Condition {
    choices: smallvec::SmallVec<[Choice; 2]>,
    required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

const SCREENS: &[(&str, &str, Choice)] = &[
    ("current", "当前", Choice::OnSelectedScreen(true)),
    ("other", "其他", Choice::OnSelectedScreen(false)),
    ("0", "0", Choice::Screen(0)),
];

/// Keep valid choices and the sign when completing a list. Compare parsed
/// choices so aliases and full-width digits do not suggest the same value.
pub(super) fn hint(term: WindowTerm<'_>, chinese: bool) -> Option<String> {
    let choose = |en, zh| if chinese { zh } else { en };
    let field = term.field?;
    let label = match field {
        WindowField::State => choose("is:", "状态："),
        WindowField::Screen => choose("screen:", "屏幕："),
        WindowField::Tag => choose("tag:", "工作区："),
        _ => return None,
    };
    if Condition::parse(term).is_some() {
        return None;
    }
    let mut complete = "";
    let mut partial = term.value;
    let mut used = smallvec::SmallVec::new();
    if let Some((head, tail)) = term.value.rsplit_once(SEPARATORS)
        && let Some(parsed) = Condition::parse(WindowTerm {
            value: head,
            ..term
        })
    {
        complete = &term.value[..term.value.len() - tail.len()];
        partial = tail;
        used = parsed.choices;
    }
    let sign = if term.excluded { "-" } else { "" };
    let mut hint = String::new();
    let mut suggest = |suffix: &str| {
        hint.push_str(if hint.is_empty() { "Try " } else { "   or " });
        hint.push_str(sign);
        hint.push_str(label);
        hint.push_str(complete);
        hint.push_str(suffix);
    };
    if field == WindowField::Tag {
        if let Some(first) = partial.strip_suffix(RANGE_DASHES).and_then(tag_number) {
            suggest(&format!("{partial}{}", (first + 2).min(LAST_TAG)));
        } else {
            let mask = match used.as_slice() {
                [Choice::Tags(mask)] => *mask,
                _ => 0,
            };
            let limit = if mask == 0 { 3 } else { 2 };
            for n in (1..=LAST_TAG)
                .filter(|n| mask & (1 << (n - 1)) == 0)
                .take(limit)
            {
                suggest(&n.to_string());
            }
        }
    } else {
        let examples = if field == WindowField::State {
            STATES
        } else {
            SCREENS
        };
        let names = examples
            .iter()
            .filter(|(_, _, value)| !used.contains(value))
            .map(|&(en, zh, _)| choose(en, zh));
        let prefix = if names.clone().any(|name| name.starts_with(partial)) {
            partial
        } else {
            ""
        };
        for name in names.filter(|name| name.starts_with(prefix)).take(4) {
            suggest(name);
        }
    }
    if hint.is_empty() {
        // All available examples already appear in the valid prefix.
        hint = format!("Try {sign}{label}{}", complete.trim_end_matches(SEPARATORS));
    }
    hint.push_str("   Ctrl+U clear");
    Some(hint)
}

impl Choice {
    fn parse(field: WindowField, value: &str) -> Option<Self> {
        Some(match field {
            WindowField::Tag => Self::Tags(tag_mask(value)?),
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
            if let ([Choice::Tags(mask)], Choice::Tags(bits)) = (choices.as_mut_slice(), choice) {
                *mask |= bits;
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
