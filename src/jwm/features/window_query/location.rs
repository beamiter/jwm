//! Shared predicates for both ranked results and the live window pickers.
//! Evaluate these first so a window on the wrong screen needs no text work.
use super::super::search_terms::{Comparison, number};
use super::super::switcher::application::same_application;
use super::{WindowField, WindowTerm};
use crate::core::models::{ClientKey, ClientState, WMClient};
use crate::jwm::Jwm;

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub(crate) struct WindowFlags: u16 {
        const FLOATING = 1 << 0;
        const FULLSCREEN = 1 << 1;
        const MAXIMIZED = 1 << 2;
        const PIP = 1 << 3;
        const URGENT = 1 << 4;
        // A minimized window can belong to the current view without being visible.
        const ON_ACTIVE_TAG = 1 << 5;
        const FOCUSED = 1 << 6;
        const FIXED = 1 << 7;
        const SAME_APP = 1 << 8;
        const SHARES_FOCUSED_TAG = 1 << 9;
    }
}

impl WindowFlags {
    fn for_view(state: &ClientState, active_tags: u32) -> Self {
        let mut flags = Self::empty();
        flags.set(Self::FLOATING, state.is_floating);
        flags.set(Self::FULLSCREEN, state.is_fullscreen);
        flags.set(Self::MAXIMIZED, state.is_maximize_realized());
        flags.set(Self::PIP, state.is_pip);
        flags.set(Self::URGENT, state.is_urgent || state.demands_attention);
        flags.set(Self::FIXED, state.is_fixed);
        flags.set(
            Self::ON_ACTIVE_TAG,
            state.is_sticky || state.tags & active_tags != 0,
        );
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

fn membership(state: &ClientState, all_tags: u32) -> u32 {
    if state.is_sticky {
        all_tags
    } else {
        state.tags & all_tags
    }
}

impl Jwm {
    // Stale selections on another or locked output cannot define peers.
    fn window_search_focus(&self) -> Option<&WMClient> {
        let selected = self.state.sel_mon?;
        let origin = self.state.clients.get(self.get_selected_client_key()?)?;
        (origin.mon == Some(selected) && !self.monitor_key_is_locked(selected)).then_some(origin)
    }

    pub(in crate::jwm::features) fn focused_workspace_mask(&self, all_tags: u32) -> u32 {
        self.window_search_focus()
            .map_or(0, |origin| membership(&origin.state, all_tags))
    }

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
        let mut flags = WindowFlags::for_view(state, monitor.get_active_tags());
        // Every monitor remembers a selection. Only the selected monitor
        // owns input focus, regardless of a scratchpad's reveal destination.
        let focused = self.state.sel_mon == Some(owner) && monitor.sel == Some(key);
        flags.set(WindowFlags::FOCUSED, focused);
        let origin = self.window_search_focus();
        let tag_mask = membership(state, all_tags);
        // Share the same focus lookup as the app comparison. Membership
        // follows the owner, never a scratchpad's reveal destination.
        flags.set(
            WindowFlags::SHARES_FOCUSED_TAG,
            origin.is_some_and(|origin| {
                origin.mon == Some(owner) && tag_mask & membership(&origin.state, all_tags) != 0
            }),
        );
        // A missing identity belongs only to the focused window itself.
        let same_app = focused
            || origin.is_some_and(|origin| {
                same_application(
                    &origin.class,
                    &origin.instance,
                    &client.class,
                    &client.instance,
                )
            });
        flags.set(WindowFlags::SAME_APP, same_app);
        Some(Location {
            tag_mask,
            monitor: number,
            on_selected_monitor: self.state.sel_mon == Some(target),
            visible: !state.is_hidden && flags.contains(WindowFlags::ON_ACTIVE_TAG),
            minimized: state.is_hidden,
            sticky: state.is_sticky,
            flags,
        })
    }
}

// Only metadata accepts lists. Punctuation in a window title stays literal.
const SEPARATORS: [char; 3] = [',', '，', '、'];
const RANGE_DASHES: [char; 2] = ['-', '－'];
const LAST_TAG: u32 = 31;

/// Only a leading equals sign on a workspace field changes list semantics.
/// The prefix belongs to the whole set, including any ranges.
fn exact_set(field: WindowField, value: &str) -> Option<&str> {
    if field == WindowField::Tag {
        value.strip_prefix(['=', '＝'])
    } else {
        None
    }
}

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

/// Encode allowed counts (one through 31) as bits, separate from tag IDs.
/// A comparison or a list then needs only one population count per window.
fn tag_count_mask(value: &str) -> Option<u32> {
    use Comparison::{AtLeast, AtMost, Equal, Greater, Inclusive, Less};
    let limit = u64::from(LAST_TAG);
    let (first, last) = match Comparison::parse(value, |unit| unit.is_empty().then_some(1))? {
        Equal(n) => (n, n),
        Inclusive(first, last) => (first, last),
        AtMost(n) => (1, n),
        AtLeast(n) => (n, limit),
        Less(n) if n <= limit => (1, n.checked_sub(1)?),
        Greater(n) if n > 0 => (n.checked_add(1)?, limit),
        _ => return None,
    };
    // Reject empty intervals even under negation, rather than excluding nothing.
    (1 <= first && first <= last && last <= limit).then(|| (1u32 << last) - (1u32 << (first - 1)))
}

#[derive(Debug)]
pub(super) struct Condition {
    choices: smallvec::SmallVec<[Choice; 2]>,
    required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Tags(u32),
    ExactTags(u32),
    TagCounts(u32),
    OnActiveTag(bool),
    OnFocusedTag,
    Screen(i32),
    OnSelectedScreen(bool),
    Visible(bool),
    Minimized,
    Sticky,
    Single,
    Multitag,
    Flag(WindowFlags, bool),
}

// Keep the values offered while typing and the executable predicates
// together. Resolve the name (and any negation) once, before visiting clients.
const STATES: &[(&str, &str, Choice)] = {
    use Choice::{Flag, Minimized, Multitag, Single, Sticky, Visible};
    &[
        ("floating", "浮动", Flag(WindowFlags::FLOATING, true)),
        ("tiled", "平铺", Flag(WindowFlags::FLOATING, false)),
        ("urgent", "紧急", Flag(WindowFlags::URGENT, true)),
        ("visible", "可见", Visible(true)),
        ("hidden", "隐藏", Visible(false)),
        ("minimized", "最小化", Minimized),
        // Keep the first and last keyboard completions for "is:m".
        ("multitag", "多工作区", Multitag),
        ("maximized", "最大化", Flag(WindowFlags::MAXIMIZED, true)),
        ("fullscreen", "全屏", Flag(WindowFlags::FULLSCREEN, true)),
        ("focused", "聚焦", Flag(WindowFlags::FOCUSED, true)),
        ("pip", "画中画", Flag(WindowFlags::PIP, true)),
        ("sticky", "粘滞", Sticky),
        ("sameapp", "同应用", Flag(WindowFlags::SAME_APP, true)),
        ("single", "单工作区", Single),
        ("fixed", "固定尺寸", Flag(WindowFlags::FIXED, true)),
        ("resizable", "可调整大小", Flag(WindowFlags::FIXED, false)),
    ]
};

const SCREENS: &[(&str, &str, Choice)] = &[
    ("current", "当前", Choice::OnSelectedScreen(true)),
    ("other", "其他", Choice::OnSelectedScreen(false)),
    ("0", "0", Choice::Screen(0)),
];

const RELATIVE_TAGS: &[(&str, &str, Choice)] = &[
    ("current", "当前", Choice::OnActiveTag(true)),
    ("focused", "聚焦", Choice::OnFocusedTag),
    ("other", "其他", Choice::OnActiveTag(false)),
];

/// Both the footer and keyboard completion use the same ordered values.
/// Preserve an already completed list prefix, including its case and digits.
pub(super) fn completions(term: WindowTerm<'_>, chinese: bool) -> Option<Vec<String>> {
    let choose = |en, zh| if chinese { zh } else { en };
    let field = term.field?;
    if !matches!(
        field,
        WindowField::State | WindowField::Screen | WindowField::Tag | WindowField::TagCount
    ) {
        return None;
    }
    let normalized = super::super::search_terms::lowercase_key(term.value);
    if Condition::parse(WindowTerm {
        value: &normalized,
        ..term
    })
    .is_some()
    {
        return None;
    }
    let exact = exact_set(field, term.value);
    let mut partial = exact.unwrap_or(term.value);
    let mut complete = &term.value[..term.value.len() - partial.len()];
    let mut used = smallvec::SmallVec::new();
    if let Some((head, tail)) = term.value.rsplit_once(SEPARATORS)
        && let Some(parsed) = Condition::parse(WindowTerm {
            value: &super::super::search_terms::lowercase_key(head),
            ..term
        })
    {
        complete = &term.value[..term.value.len() - tail.len()];
        partial = tail;
        used = parsed.choices;
    }
    let normalized_partial = super::super::search_terms::lowercase_key(partial);
    let mut suggestions = Vec::new();
    let mut suggest = |suffix: &str| {
        suggestions.push(format!("{complete}{suffix}"));
    };
    let count = field == WindowField::TagCount;
    if field == WindowField::Tag || count {
        let range_start = partial.strip_suffix(RANGE_DASHES).or_else(|| {
            if count {
                partial
                    .strip_suffix("..")
                    .or_else(|| partial.strip_suffix("．．"))
            } else {
                None
            }
        });
        if let Some(first) = range_start.and_then(tag_number) {
            suggest(&format!("{partial}{}", (first + 2).min(LAST_TAG)));
        } else if count
            && matches!(
                partial,
                "=" | "＝" | "<" | "＜" | "<=" | "＜＝" | "≤" | ">" | "＞" | ">=" | "＞＝" | "≥"
            )
        {
            suggest(&format!("{partial}2"));
        } else if count && used.is_empty() {
            suggest("2");
            suggest("2-4");
        } else if exact.is_some() && used.is_empty() {
            suggest("1");
            suggest(if chinese { "1、2" } else { "1,2" });
        } else {
            let mask = used
                .iter()
                .find_map(|choice| match choice {
                    Choice::Tags(mask) | Choice::ExactTags(mask) | Choice::TagCounts(mask) => {
                        Some(*mask)
                    }
                    _ => None,
                })
                .unwrap_or(0);
            let names = RELATIVE_TAGS
                .iter()
                .filter(|(_, _, value)| !used.contains(value));
            let matches = |(en, zh, _): &(&str, &str, Choice)| {
                en.starts_with(&normalized_partial) || zh.starts_with(&normalized_partial)
            };
            if !count && exact.is_none() && !partial.is_empty() && names.clone().any(matches) {
                for &(en, zh, _) in names.filter(|&name| matches(name)) {
                    suggest(choose(en, zh));
                }
            } else {
                // Continue a numeric list with unused numbers. A bare field
                // also introduces relative workspace choices.
                let numeric =
                    count || exact.is_some() || matches!(used.as_slice(), [Choice::Tags(_)]);
                for n in (1..=LAST_TAG)
                    .filter(|n| mask & (1 << (n - 1)) == 0)
                    .take(if numeric { 2 } else { 1 })
                {
                    suggest(&n.to_string());
                }
                if !numeric {
                    for &(en, zh, _) in names {
                        suggest(choose(en, zh));
                    }
                }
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
        let prefix = if names
            .clone()
            .any(|name| name.starts_with(&normalized_partial))
        {
            normalized_partial.as_str()
        } else {
            ""
        };
        for name in names.filter(|name| name.starts_with(prefix)).take(4) {
            suggest(name);
        }
    }
    if suggestions.is_empty() {
        // All available examples already appear in the valid prefix.
        suggestions.push(complete.trim_end_matches(SEPARATORS).to_owned());
    }
    Some(suggestions)
}

impl Choice {
    fn parse(field: WindowField, value: &str) -> Option<Self> {
        Some(match field {
            WindowField::Tag => {
                let value = match value {
                    "focussed" | "焦点" => "focused",
                    other => other,
                };
                if let Some(&(_, _, choice)) = RELATIVE_TAGS
                    .iter()
                    .find(|&&(en, zh, _)| value == en || value == zh)
                {
                    choice
                } else {
                    Self::Tags(tag_mask(value)?)
                }
            }
            WindowField::TagCount => Self::TagCounts(tag_count_mask(value)?),
            WindowField::Screen => match value {
                "current" | "当前" => Self::OnSelectedScreen(true),
                "other" | "其他" => Self::OnSelectedScreen(false),
                _ => Self::Screen(i32::try_from(number(value)?).ok()?),
            },
            WindowField::State => {
                let value = match value {
                    "minimised" => "minimized",
                    "maximised" => "maximized",
                    "focussed" | "焦点" => "focused",
                    "黏滞" => "粘滞",
                    "singletag" | "单标签" => "single",
                    "多标签" => "multitag",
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
            // Sticky windows are projected onto every workspace but do
            // not have an explicit assignment to compare against the set.
            Self::ExactTags(mask) => !location.sticky && location.tag_mask == mask,
            Self::TagCounts(mask) => {
                let count = location.tag_mask.count_ones();
                !location.sticky && count != 0 && mask & (1 << (count - 1)) != 0
            }
            Self::OnFocusedTag => location.flags.contains(WindowFlags::SHARES_FOCUSED_TAG),
            Self::OnActiveTag(current) => {
                location.flags.contains(WindowFlags::ON_ACTIVE_TAG) == current
            }
            Self::Screen(number) => location.monitor == number,
            Self::OnSelectedScreen(here) => location.on_selected_monitor == here,
            Self::Visible(visible) => location.visible == visible,
            Self::Minimized => location.minimized,
            Self::Sticky => location.sticky,
            // The search mask contains only configured tags. Sticky windows
            // project onto every tag without an explicit assignment.
            Self::Single => !location.sticky && location.tag_mask.is_power_of_two(),
            Self::Multitag => !location.sticky && location.tag_mask.count_ones() > 1,
            Self::Flag(flag, required) => location.flags.contains(flag) == required,
        }
    }
}

impl Condition {
    pub(super) fn depends_on_fixed_size(&self) -> bool {
        self.choices.iter().any(
            |choice| matches!(choice, Choice::Flag(flag, _) if flag.contains(WindowFlags::FIXED)),
        )
    }

    pub(super) fn parse(term: WindowTerm<'_>) -> Option<Self> {
        let field = term.field?;
        let mut choices = smallvec::SmallVec::new();
        let mut tags = 0;
        let exact = exact_set(field, term.value);
        // Validate the entire list before it becomes actionable, including
        // under negation. Fold tag alternatives into one membership test.
        for value in exact.unwrap_or(term.value).split(SEPARATORS) {
            let choice = Choice::parse(field, value)?;
            match choice {
                Choice::Tags(bits) | Choice::TagCounts(bits) => tags |= bits,
                _ if exact.is_some() => return None,
                Choice::OnActiveTag(_) | Choice::OnFocusedTag if choices.contains(&choice) => {}
                _ => choices.push(choice),
            }
        }
        if tags != 0 {
            choices.push(if field == WindowField::TagCount {
                Choice::TagCounts(tags)
            } else if exact.is_some() {
                Choice::ExactTags(tags)
            } else {
                Choice::Tags(tags)
            });
        }
        Some(Self {
            choices,
            required: !term.excluded,
        })
    }

    pub(super) fn requested_tags(&self, active: u32, current: bool, focused: u32) -> Option<u32> {
        if !self.required {
            return None;
        }
        self.choices
            .iter()
            .filter_map(|choice| match choice {
                Choice::Tags(mask) | Choice::ExactTags(mask) => Some(*mask),
                Choice::OnActiveTag(true) => Some(active),
                Choice::OnFocusedTag => Some(focused),
                // A current multi-tag window never matches "other", even
                // if a separate number in the list admits that window.
                Choice::OnActiveTag(false) => Some(if current { 0 } else { !active }),
                _ => None,
            })
            .reduce(|a, b| a | b)
    }

    pub(super) fn matches(&self, location: Location) -> bool {
        self.choices.iter().any(|choice| choice.matches(location)) == self.required
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::window_query::{LiveFilter, WindowFilter};

    #[test]
    fn fixed_size_filters_follow_live_hints_independently_of_placement() {
        let mut state = ClientState::default();
        for fixed in [false, true, false] {
            state.is_fixed = fixed;
            for floating in [false, true] {
                state.is_floating = floating;
                let location = Location {
                    flags: WindowFlags::for_view(&state, 1),
                    ..Default::default()
                };
                for (query, expected) in [
                    ("is:fixed", fixed),
                    ("状态：固定尺寸", fixed),
                    ("is:resizable", !fixed),
                    ("状态：可调整大小", !fixed),
                    ("-is:fixed", !fixed),
                    ("-状态：可调整大小", fixed),
                    ("is:fixed,resizable", true),
                    ("is:fixed is:resizable", false),
                    ("-is:fixed,resizable", false),
                    ("is:fixed,floating", fixed || floating),
                    ("is:resizable -is:floating", !fixed && !floating),
                    ("is:fixed,unknown", false),
                    ("-is:resizable,", false),
                ] {
                    let matches = |filter: &WindowFilter<'_>| {
                        filter.matches(["Window", "App", ""], &mut [None, None, None], || {
                            Some(location)
                        })
                    };
                    let live = LiveFilter::parse(query);
                    let ranked = WindowFilter::ranked(query);
                    assert_eq!(
                        live.filter.as_ref().is_some_and(matches),
                        expected,
                        "{query}, fixed={fixed}, floating={floating}"
                    );
                    assert_eq!(
                        ranked.as_ref().is_some_and(|(_, filter)| matches(filter)),
                        expected,
                        "{query}, fixed={fixed}, floating={floating}"
                    );
                }
            }
        }
    }
}
