//! Window search syntax shared by the launcher and the three live pickers.
//! Parse once per edit, before walking any windows. An incomplete condition
//! must not silently broaden the selection when the user releases Alt.

mod location;

use super::search_terms::TextTerm;
use crate::core::models::{ClientKey, WMClient};
use crate::jwm::Jwm;
use location::Condition;
pub(super) use location::{Location, WindowFlags};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WindowField {
    Title,
    Class,
    Instance,
    Application,
    Tag,
    TagCount,
    Screen,
    State,
}

pub(super) type WindowTerm<'a> = super::search_terms::Term<'a, WindowField>;

#[cfg(test)]
impl WindowTerm<'_> {
    /// Both the query and the window fields are already case folded. Keep
    /// the three fields separate so a phrase cannot straddle two of them.
    pub(super) fn matches_text(&self, fields: &[String; 3]) -> bool {
        matches_field(self.field, self.excluded, |index| {
            fields[index].contains(self.value)
        })
    }
}

fn matches_field(
    field: Option<WindowField>,
    excluded: bool,
    mut contains: impl FnMut(usize) -> bool,
) -> bool {
    let found = match field {
        None => (0..3).any(contains),
        Some(WindowField::Title) => contains(0),
        Some(WindowField::Class) => contains(1),
        Some(WindowField::Instance) => contains(2),
        Some(WindowField::Application) => (1..3).any(contains),
        _ => return false, // Location predicates never search a title.
    };
    found != excluded
}

fn window_field(key: &str) -> Option<WindowField> {
    match key {
        "title" | "标题" => Some(WindowField::Title),
        "class" | "类名" => Some(WindowField::Class),
        "instance" | "实例" => Some(WindowField::Instance),
        "app" | "application" | "应用" => Some(WindowField::Application),
        "tag" | "标签" | "工作区" => Some(WindowField::Tag),
        "tagcount" | "工作区数" | "标签数" => Some(WindowField::TagCount),
        "screen" | "屏幕" => Some(WindowField::Screen),
        "is" | "状态" => Some(WindowField::State),
        _ => None,
    }
}

pub(super) fn window_terms(input: &str) -> Option<Vec<WindowTerm<'_>>> {
    super::search_terms::parse(input, window_field)
}

/// Parse the first unfinished metadata condition once for its footer and
/// keyboard action. Values retain the user's completed list prefix.
pub(super) struct FilterSuggestions {
    range: std::ops::Range<usize>,
    removed_chars: usize,
    label: &'static str,
    excluded: bool,
    values: Vec<String>,
}

impl FilterSuggestions {
    pub(super) fn parse(needle: &str) -> Option<Self> {
        let raw = needle.trim_end();
        let completed;
        let input = if raw.ends_with([':', '：']) {
            completed = format!("{raw}?");
            &completed
        } else {
            raw
        };
        let terms = super::search_terms::parse(input, |key| {
            window_field(&super::search_terms::lowercase_key(key))
                .map(|field| (field, !key.is_ascii()))
        })?;
        terms.into_iter().find_map(|term| {
            let (field, chinese) = term.field?;
            let label = match (field, chinese) {
                (WindowField::State, false) => "is:",
                (WindowField::State, true) => "状态：",
                (WindowField::Screen, false) => "screen:",
                (WindowField::Screen, true) => "屏幕：",
                (WindowField::TagCount, false) => "tagcount:",
                (WindowField::TagCount, true) => "工作区数：",
                (WindowField::Tag, false) => "tag:",
                (WindowField::Tag, true) => "工作区：",
                _ => return None,
            };
            let values = location::completions(
                WindowTerm {
                    field: Some(field),
                    value: term.value,
                    excluded: term.excluded,
                    quoted: term.quoted,
                },
                chinese,
            )?;
            // Values borrow input. Clamp away only the placeholder appended
            // after an empty final field, before recording its source range.
            let start = term.value.as_ptr() as usize - input.as_ptr() as usize;
            let end = (start + term.value.len()).min(raw.len());
            Some(Self {
                range: start..end,
                removed_chars: raw[start..end].chars().count(),
                label,
                excluded: term.excluded,
                values,
            })
        })
    }

    /// The launcher parses its scope separately. Keep the replacement range
    /// relative to the original query, including its untouched scope prefix.
    pub(super) fn shift(&mut self, prefix_bytes: usize) {
        self.range.start += prefix_bytes;
        self.range.end += prefix_bytes;
    }

    fn value(&self, last: bool) -> &str {
        &self.values[if last { self.values.len() - 1 } else { 0 }]
    }

    pub(super) fn fits(&self, query_chars: usize, last: bool, limit: usize) -> bool {
        query_chars
            .checked_sub(self.removed_chars)
            .and_then(|kept| kept.checked_add(self.value(last).chars().count()))
            .is_some_and(|length| length <= limit)
    }

    pub(super) fn hint(&self) -> String {
        let sign = if self.excluded { "-" } else { "" };
        let mut hint = String::new();
        for value in &self.values {
            hint.push_str(if hint.is_empty() { "Try " } else { "   or " });
            hint.push_str(sign);
            hint.push_str(self.label);
            hint.push_str(value);
        }
        hint.push_str("   Ctrl+U clear");
        hint
    }

    pub(super) fn complete(&self, query: &str, last: bool) -> String {
        let mut next = query.to_owned();
        next.replace_range(self.range.clone(), self.value(last));
        next
    }
}

#[cfg(test)]
fn filter_hint(needle: &str) -> Option<String> {
    Some(FilterSuggestions::parse(needle)?.hint())
}

#[cfg(test)]
fn complete_filter(needle: &str, last: bool) -> Option<String> {
    Some(FilterSuggestions::parse(needle)?.complete(needle, last))
}

/// Keep metadata separate from text so even a condition at the end of
/// a query can rule out a client before any title is scanned or allocated.
#[derive(Default)]
pub(super) struct WindowFilter<'a> {
    conditions: smallvec::SmallVec<[Condition; 2]>,
    text: Vec<TextTerm<'a, WindowField>>,
}

impl<'a> WindowFilter<'a> {
    fn push(&mut self, term: WindowTerm<'a>) -> Option<()> {
        if matches!(
            term.field,
            Some(
                WindowField::Tag | WindowField::TagCount | WindowField::Screen | WindowField::State
            )
        ) {
            self.conditions.push(Condition::parse(term)?);
        } else {
            self.text.push(TextTerm::new(term));
        }
        Some(())
    }

    /// The launcher ranks ordinary words. Quotes, exclusions and named
    /// fields stay strict, just like every term in the three live pickers.
    pub(super) fn ranked(needle: &'a str) -> Option<(Cow<'a, str>, Self)> {
        let mut filter = Self::default();
        let text = super::search_terms::ranked(needle, window_field, |term| filter.push(term))?;
        Some((text, filter))
    }

    pub(super) fn matches(
        &self,
        fields: [&str; 3],
        folded: &mut [Option<String>; 3],
        location: impl FnOnce() -> Option<Location>,
    ) -> bool {
        if !self.conditions.is_empty() {
            let Some(location) = location() else {
                return false;
            };
            if !self
                .conditions
                .iter()
                .all(|condition| condition.matches(location))
            {
                return false;
            }
        }
        self.text.iter().all(|term| {
            matches_field(term.field, term.excluded, |i| {
                term.contains(fields[i], &mut folded[i])
            })
        })
    }
}

/// Invalid filters have no actionable result, including during a key repeat.
pub(super) struct LiveFilter<'a> {
    filter: Option<WindowFilter<'a>>,
    all_tags: u32,
}

impl<'a> LiveFilter<'a> {
    pub(super) fn depends_on_fixed_size(&self) -> bool {
        self.filter.as_ref().is_some_and(|filter| {
            filter
                .conditions
                .iter()
                .any(Condition::depends_on_fixed_size)
        })
    }

    pub(super) fn parse(lowercase_query: &'a str) -> Self {
        let filter = window_terms(lowercase_query).and_then(|terms| {
            let mut filter = WindowFilter::default();
            for term in terms {
                filter.push(term)?;
            }
            Some(filter)
        });
        let all_tags = if filter.as_ref().is_some_and(|f| !f.conditions.is_empty()) {
            crate::config::CONFIG.load().tagmask()
        } else {
            0
        };
        Self { filter, all_tags }
    }

    /// Eligibility and the opening generation remain the caller's policy.
    pub(super) fn matches_client(&self, wm: &Jwm, key: ClientKey, client: &WMClient) -> bool {
        self.filter.as_ref().is_some_and(|filter| {
            filter.matches(
                [&client.name, &client.class, &client.instance],
                &mut [None, None, None],
                || wm.window_search_location(key, client, self.all_tags),
            )
        })
    }

    /// A multi-tag window must meet every condition. In the workspace
    /// grid only show its copies on the explicitly requested workspaces.
    pub(super) fn workspace_mask(&self, active: u32, current: bool, focused: u32) -> u32 {
        let Some(filter) = &self.filter else { return 0 };
        filter
            .conditions
            .iter()
            .filter_map(|condition| condition.requested_tags(active, current, focused))
            .reduce(|a, b| a | b)
            .unwrap_or(u32::MAX)
    }

    #[cfg(test)]
    fn matches(&self, name: &str, class: &str, instance: &str) -> bool {
        self.filter.as_ref().is_some_and(|filter| {
            filter.matches([name, class, instance], &mut [None, None, None], || None)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::search_terms::lowercase_key;

    fn matches(input: &str, name: &str, class: &str, instance: &str) -> bool {
        LiveFilter::parse(&lowercase_key(input)).matches(name, class, instance)
    }

    #[test]
    fn invalid_conditions_suggest_examples_but_quoted_literals_never_do() {
        for (query, expected) in [
            ("title:notes is:", "is:floating"),
            ("-状态：错误", "-状态：紧急"),
            ("tag:0", "tag:1"),
            ("-工作区：", "-工作区：1"),
            ("screen:-1", "screen:current"),
            ("屏幕：", "屏幕：其他"),
        ] {
            assert!(filter_hint(query).unwrap().contains(expected), "{query}");
        }
        for (input, alternatives) in [
            (
                "is:m",
                "Try is:minimized   or is:multitag   or is:maximized",
            ),
            ("is:mu", "Try is:multitag"),
            ("is:s", "Try is:sticky   or is:sameapp   or is:single"),
            ("-is:urgent,sa", "Try -is:urgent,sameapp"),
            ("－状态：聚焦、同", "Try -状态：聚焦、同应用"),
            ("-is:sticky,si", "Try -is:sticky,single"),
            ("－状态：紧急、多", "Try -状态：紧急、多工作区"),
            ("状态：单工", "Try 状态：单工作区"),
            (
                "title:notes -is:f",
                "Try -is:floating   or -is:fullscreen   or -is:focused   or -is:fixed",
            ),
            ("-is:urgent,fo", "Try -is:urgent,focused"),
            ("状态：紧急、聚", "Try 状态：紧急、聚焦"),
            (
                "is:焦点,f",
                "Try is:焦点,floating   or is:焦点,fullscreen   or is:焦点,fixed",
            ),
            ("is:r", "Try is:resizable"),
            ("-状态：固定", "Try -状态：固定尺寸"),
            ("状态：最", "Try 状态：最小化   or 状态：最大化"),
            ("-状态：画", "Try -状态：画中画"),
            ("-屏幕：当", "Try -屏幕：当前"),
            ("标题：浮动 -screen:o", "Try -screen:other"),
            (
                "-is:urgent,m",
                "Try -is:urgent,minimized   or -is:urgent,multitag   or -is:urgent,maximized",
            ),
            ("状态：紧急，画", "Try 状态：紧急，画中画"),
            ("-屏幕：０、当", "Try -屏幕：０、当前"),
            (
                "tag:",
                "Try tag:1   or tag:current   or tag:focused   or tag:other",
            ),
            ("-tag:1-3,fo", "Try -tag:1-3,focused"),
            ("－工作区：当前、聚", "Try -工作区：当前、聚焦"),
            ("-tag:1-3,c", "Try -tag:1-3,current"),
            ("－标签：１、其", "Try -工作区：１、其他"),
            (
                "工作区：当前、",
                "Try 工作区：当前、1   or 工作区：当前、聚焦   or 工作区：当前、其他",
            ),
            ("tagcount:", "Try tagcount:2   or tagcount:2-4"),
            ("－工作区数：＞＝", "Try -工作区数：＞＝2"),
            ("tagcount:2-4,", "Try tagcount:2-4,1   or tagcount:2-4,5"),
            ("tagcount:1..31,", "Try tagcount:1..31"),
            ("tag:=", "Try tag:=1   or tag:=1,2"),
            ("－工作区：＝", "Try -工作区：＝1   or -工作区：＝1、2"),
            ("-tag:=1,3,", "Try -tag:=1,3,2   or -tag:=1,3,4"),
            ("tag:=1-31,", "Try tag:=1-31"),
            ("tag:=1,f", "Try tag:=1,2   or tag:=1,3"),
            ("tag:1,", "Try tag:1,2   or tag:1,3"),
            ("tag:1-3,", "Try tag:1-3,4   or tag:1-3,5"),
            ("-tag:1,3-", "Try -tag:1,3-5"),
            ("tag:30-", "Try tag:30-31"),
            ("tag:1-31,", "Try tag:1-31"),
            (
                "is:minimised,m",
                "Try is:minimised,multitag   or is:minimised,maximized",
            ),
            ("状态：minimized、最", "Try 状态：minimized、最大化"),
            ("-screen:当前,０,", "Try -screen:当前,０,other"),
            ("屏幕：当前、其他、０、", "Try 屏幕：当前、其他、０"),
            (r#"title:"状态：浮" is:u"#, "Try is:urgent"),
        ] {
            assert_eq!(
                filter_hint(input).unwrap(),
                format!("{alternatives}   Ctrl+U clear")
            );
        }
        for literal in [
            r#""is:wrong""#,
            "title:is:",
            r#"title:"draft is:"#,
            "class:editor -is:minimized",
            "tag:1,2 -is:urgent,sticky screen:current,2",
            "tag:current,1-2 -标签：其他",
            "is:focused -状态：聚焦",
            r#""is:urgent,""#,
            "tag:3",
            "tagcount:>=2",
            r#""tagcount:""#,
            "screen:0",
            "https:",
        ] {
            assert_eq!(filter_hint(literal), None, "{literal}");
        }
    }

    #[test]
    fn filter_completion_accepts_the_displayed_order_without_rewriting_other_text() {
        for (query, first, last) in [
            ("is:m", "is:minimized", "is:maximized"),
            ("is:s", "is:sticky", "is:single"),
            ("-is:sa", "-is:sameapp", "-is:sameapp"),
            ("状态：同应", "状态：同应用", "状态：同应用"),
            ("-is:mu", "-is:multitag", "-is:multitag"),
            ("is:sticky,si", "is:sticky,single", "is:sticky,single"),
            ("－状态：多", "－状态：多工作区", "－状态：多工作区"),
            ("状态：单工", "状态：单工作区", "状态：单工作区"),
            ("-is:URGENT,fo", "-is:URGENT,focused", "-is:URGENT,focused"),
            ("is:", "is:floating", "is:visible"),
            ("IS:M  ", "IS:minimized  ", "IS:maximized  "),
            ("－状态：最", "－状态：最小化", "－状态：最大化"),
            ("tag:", "tag:1", "tag:other"),
            ("-tag:1-3,fo", "-tag:1-3,focused", "-tag:1-3,focused"),
            ("工作区：聚", "工作区：聚焦", "工作区：聚焦"),
            ("tagcount:", "tagcount:2", "tagcount:2-4"),
            ("-tagcount:2-", "-tagcount:2-4", "-tagcount:2-4"),
            ("TAGCOUNT:≥", "TAGCOUNT:≥2", "TAGCOUNT:≥2"),
            (
                "标签数：３０．．",
                "标签数：３０．．31",
                "标签数：３０．．31",
            ),
            ("tagcount:2,c", "tagcount:2,1", "tagcount:2,3"),
            (
                "标题：文档 －工作区数：１、",
                "标题：文档 －工作区数：１、2",
                "标题：文档 －工作区数：１、3",
            ),
            ("tag:=", "tag:=1", "tag:=1,2"),
            ("-tag:=1-3,", "-tag:=1-3,4", "-tag:=1-3,5"),
            ("-tag:=1-", "-tag:=1-3", "-tag:=1-3"),
            ("tag:=1,c", "tag:=1,2", "tag:=1,3"),
            (
                "title:notes -tag:=1,",
                "title:notes -tag:=1,2",
                "title:notes -tag:=1,3",
            ),
            (
                "工作区：＝１－３、",
                "工作区：＝１－３、4",
                "工作区：＝１－３、5",
            ),
            ("tag:1-3,", "tag:1-3,4", "tag:1-3,5"),
            ("工作区：１－３、", "工作区：１－３、4", "工作区：１－３、5"),
            (
                "屏幕：当前、其他、０、",
                "屏幕：当前、其他、０",
                "屏幕：当前、其他、０",
            ),
            (r#"is:"m""#, r#"is:"minimized""#, r#"is:"maximized""#),
            (
                "标题：İ Café is:m tag:3",
                "标题：İ Café is:minimized tag:3",
                "标题：İ Café is:maximized tag:3",
            ),
        ] {
            assert_eq!(
                complete_filter(query, false).as_deref(),
                Some(first),
                "{query}"
            );
            assert_eq!(
                complete_filter(query, true).as_deref(),
                Some(last),
                "{query}"
            );
            assert!(filter_hint(query.trim_end()).is_some(), "{query}");
            let normalized = super::super::search_terms::lowercase_key(first);
            assert!(LiveFilter::parse(&normalized).filter.is_some(), "{first}");
        }
        for query in [
            r#""is:m""#,
            r#"title:"is:m""#,
            "title:is:m",
            "title:",
            "is:minimized",
            "-",
            "is:m title: editor",
            r#"title:"unfinished is:m"#,
        ] {
            assert_eq!(complete_filter(query, false), None, "{query}");
        }
    }

    #[test]
    fn composed_and_decomposed_forms_have_identical_substring_and_exclusion_behavior() {
        for text in ["Cafe\u{301}", "Café"] {
            for query in ["title:café", "cafe\u{301}", "-cafe", r#""café""#] {
                assert!(matches(query, text, "", ""), "{query} / {text}");
            }
            for query in ["title:cafe", "-cafe\u{301}", "-café"] {
                assert!(!matches(query, text, "", ""), "{query} / {text}");
            }
        }
        assert!(matches("title:ǰ", "J\u{30c}", "", ""));
        assert!(matches("title:한", "한", "", ""));
    }

    #[test]
    fn short_lookups_and_long_prefilters_match_canonical_keys() {
        for field in [
            "Cafe\u{1ab7}\u{301}",
            "Cafe\u{301}",
            "J\u{030c}",
            "e\u{0341}",
            "A\u{f900}\u{2f800}K",
            "A\u{037e}B\u{1fef}C",
            "XKİ",
            "ẞ",
            "中文 Café",
            "Scope: 🧑‍💻",
        ] {
            for prefix in ["", "短标题 ", &"Ab ".repeat(100)] {
                let name = format!("{prefix}{field}");
                let folded = lowercase_key(&name);
                for needle in [
                    "cafe",
                    "café",
                    "é",
                    "j",
                    "ǰ",
                    "豈",
                    "丽",
                    "a豈丽k",
                    ";",
                    "`",
                    "a;b",
                    "ki",
                    "ß",
                    "🧑‍💻",
                ] {
                    assert_eq!(
                        matches(&format!("title:{needle}"), &name, "", ""),
                        folded.contains(needle),
                        "{name:?}, {needle:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn live_and_ranked_filters_agree_on_flags_screens_and_invalid_exclusions() {
        let location = Location {
            tag_mask: 0b110,
            monitor: 12,
            visible: true,
            flags: WindowFlags::FLOATING
                | WindowFlags::URGENT
                | WindowFlags::MAXIMIZED
                | WindowFlags::ON_ACTIVE_TAG,
            ..Default::default()
        };
        for (query, expected) in [
            ("screen:１２ tag:2 tag:３ -is:sticky is:visible", true),
            ("tag:1,2 screen:current,12 is:sticky,minimized,urgent", true),
            ("tag:2 tag:3", true),
            ("tagcount:2 tag:3", true),
            ("tagcount:2 tag:1", false),
            ("tagcount:2 tag:current", true),
            ("tagcount:1-3 tagcount:>2", false),
            ("tagcount:1,2,5-7 is:visible", true),
            ("工作区数：＞＝２ 标签数：＜３", true),
            ("-tagcount:≤2", false),
            ("-tagcount:=3", true),
            ("tag:=2", false),
            ("tag:=2,3", true),
            ("tag:=2,3,4", false),
            ("tag:=2-3 tag:current", true),
            ("tag:=2 tag:=3", false),
            ("标签：＝３、２、３", true),
            ("tag:current screen:other", true),
            ("标签：当前 －工作区：其他", true),
            ("tag:1,current,4-5 -tag:other,5", true),
            ("tag:other,current tag:3", true),
            ("-tag:other,current", false),
            ("-tag:current", false),
            ("tag:other", false),
            ("tag:current tag:other", false),
            ("is:focused", false),
            ("is:urgent,focused", true),
            ("－状态：聚焦", true),
            ("-is:focused,urgent", false),
            ("工作区：１、３ 屏幕：当前，１２ 状态：平铺、最大化", true),
            ("tag:2,4 tag:3 is:tiled,hidden", false),
            ("tag:1,2 tag:1", false),
            ("tag:1,4", false),
            ("tag:1-2 tag:3-4", true),
            ("tag:1-2 tag:4-5", false),
            ("tag:5-7,3 class:editor", true),
            ("tag:1-5 -tag:3-4", false),
            ("-tag:1,4-31", true),
            ("工作区：１－３、５ －标签：４-８", true),
            ("-tag:1,4 -is:tiled,hidden -screen:current,2", true),
            ("-tag:1,3", false),
            ("－状态：隐藏，紧急", false),
            ("-screen:12,0", false),
            ("-is:visible,hidden", false),
            ("is:tiled,floating -is:sticky,pip", true),
            ("屏幕：其他 状态：最大化 状态：浮动 状态：紧急", true),
            ("-is:tiled -is:pip -is:fullscreen -is:minimised", true),
            ("is:maximised class:editor -title:draft", true),
            ("状态：全屏", false),
            ("状态：画中画", false),
            ("is:tiled", false),
            ("is:sticky", false),
            ("is:hidden", false),
            ("-is:urgent", false),
            ("-tag:3", false),
            ("-screen:12", false),
            ("-screen:current", true),
            ("-screen:-1", false),
            ("-tag:0", false),
            ("-tag:32", false),
            ("-is:", false),
            ("-is:unknown", false),
            ("-screen:２１４７４８３６４８", false),
            ("-tag:99999999999999999999999", false),
        ] {
            let live = LiveFilter::parse(query);
            let ranked = WindowFilter::ranked(query);
            let check = |filter: &WindowFilter<'_>| {
                filter.matches(
                    ["Report", "Editor", "Main"],
                    &mut [None, None, None],
                    || Some(location),
                )
            };
            assert_eq!(live.filter.as_ref().is_some_and(check), expected, "{query}");
            assert_eq!(
                ranked.as_ref().is_some_and(|(_, f)| check(f)),
                expected,
                "{query}"
            );
        }
    }

    #[test]
    fn membership_counts_only_explicit_workspaces_in_both_search_paths() {
        for (tag_mask, sticky, single, multi) in [
            (0, false, false, false),
            (1, false, true, false),
            (1 << 30, false, true, false),
            (1 | (1 << 30), false, false, true),
            (0b1111, false, false, true),
            (1, true, false, false),
            (0b1111, true, false, false),
        ] {
            let location = Location {
                tag_mask,
                sticky,
                minimized: true,
                ..Default::default()
            };
            for (query, expected) in [
                ("tag:=1", !sticky && tag_mask == 1),
                ("tag:=31,1", !sticky && tag_mask == (1 | (1 << 30))),
                ("工作区：＝４、１－３", !sticky && tag_mask == 0b1111),
                ("tag:=1-3,2-4,2 is:minimized", !sticky && tag_mask == 0b1111),
                ("-tag:=1-4", sticky || tag_mask != 0b1111),
                ("tagcount:1", single),
                ("标签数：＝１", single),
                ("tagcount:2-31", multi),
                ("tagcount:>1", multi),
                ("工作区数：≥２", multi),
                ("tagcount:1..31", single || multi),
                (
                    "tagcount:<3",
                    single || (multi && tag_mask.count_ones() == 2),
                ),
                ("tagcount:>=2 is:minimized", multi),
                (
                    "工作区数：２、４－６",
                    multi && matches!(tag_mask.count_ones(), 2 | 4..=6),
                ),
                ("tagcount:2", multi && tag_mask.count_ones() == 2),
                ("-tagcount:2", !multi || tag_mask.count_ones() != 2),
                ("－工作区数：１．．３１", !single && !multi),
                ("is:single", single),
                ("状态：单工作区", single),
                ("is:singletag", single),
                ("状态：单标签", single),
                ("is:multitag", multi),
                ("状态：多工作区", multi),
                ("状态：多标签", multi),
                ("is:multitag is:minimized", multi),
                ("is:single,multitag", single || multi),
                ("is:multitag,sticky", multi || sticky),
                ("is:single is:multitag", false),
                ("-is:single", !single),
                ("－状态：多工作区、粘滞", !multi && !sticky),
                ("tag:1 is:multitag", multi && tag_mask & 1 != 0),
            ] {
                let check = |filter: &WindowFilter<'_>| {
                    filter.matches(["Notes", "Editor", ""], &mut [None, None, None], || {
                        Some(location)
                    })
                };
                assert_eq!(
                    LiveFilter::parse(query).filter.as_ref().is_some_and(check),
                    expected,
                    "{query} {location:?}"
                );
                assert_eq!(
                    WindowFilter::ranked(query)
                        .as_ref()
                        .is_some_and(|(_, f)| check(f)),
                    expected,
                    "{query} {location:?}"
                );
            }
        }
    }

    #[test]
    fn invalid_alternatives_cancel_the_entire_group_even_when_excluded() {
        for term in [
            "is:urgent,",
            "is:urgent,unknown",
            "is:focused,",
            "is:sameap",
            "is:single,same",
            "状态：同应用、",
            "is:multi",
            "is:single,multita",
            "状态：多工作区、单工作",
            "is:urgent,focuse",
            "状态：紧急、聚",
            "is:hidden,,visible",
            "状态：紧急， 最小化",
            "tagcount:",
            "tagcount:0",
            "tagcount:32",
            "tagcount:2-",
            "tagcount:4-2",
            "tagcount:2..",
            "tagcount:..2",
            "tagcount:2..32",
            "tagcount:0-2",
            "tagcount:2ms",
            "tagcount:2,",
            "tagcount:2,other",
            "tagcount:2,3,,4",
            "tagcount:4294967296",
            "tagcount:>4294967295",
            "tagcount:>31",
            "tagcount:>0",
            "tagcount:<32",
            "tagcount:<1",
            "tagcount:>=",
            "tagcount:<=2-4",
            "tagcount:==2",
            "工作区数：２－",
            "标签数：＞＝３２",
            "工作区数：１、当前",
            "tag:,2",
            "tag:=",
            "tag:=,2",
            "tag:=1,",
            "tag:=1-",
            "tag:=1,=3",
            "tag:1,=3",
            "tag:==2",
            "tag:=3-1",
            "tag:=1-32",
            "tag:=0",
            "tag:=1,4294967296",
            "tag:=current",
            "tag:=other,2",
            "标签：＝１、聚焦",
            "工作区：＝１、、３",
            "screen:=1",
            "is:=urgent",
            "tag:1,0",
            "tag:1,32",
            "tag:0-2",
            "tag:3-0",
            "tag:4-3",
            "tag:31-32",
            "tag:32-33",
            "tag:1-4294967295",
            "tag:4294967296-31",
            "tag:1-2,4-",
            "tag:current,",
            "tag:current,oth",
            "tag:other,1-",
            "tag:focuse",
            "tag:focused,",
            "工作区：焦点、错误",
            "tag:1-current",
            "工作区：当前－其他",
            "tag:-2",
            "tag:3--5",
            "tag:1-3-5",
            "工作区：１－",
            "工作区：３－２、５",
            "工作区：２、",
            "screen:1-2",
            "screen:,current",
            "screen:0,",
            "screen:other,-1",
            "屏幕：当前，２１４７４８３６４８",
        ] {
            for sign in ["", "-"] {
                let query = format!("title:report {sign}{term}");
                let live = LiveFilter::parse(&query);
                assert!(live.filter.is_none(), "{query}");
                assert_eq!(live.workspace_mask(1, true, 0), 0, "{query}");
                assert!(WindowFilter::ranked(&query).is_none(), "{query}");
            }
        }
    }

    #[test]
    fn inclusive_tag_ranges_match_the_union_of_each_constituent_bit() {
        for first in 1..=31 {
            let mut expected = 0u32;
            for last in first..=31 {
                expected |= 1 << (last - 1);
                let query = format!("tag:{first}-{last}");
                assert_eq!(
                    LiveFilter::parse(&query).workspace_mask(1, true, 0),
                    expected,
                    "{query}"
                );
            }
        }
    }

    #[test]
    fn workspace_grid_limits_copies_to_positive_tag_choices() {
        for (query, mask) in [
            ("tagcount:2", u32::MAX),
            ("-tagcount:2-3", u32::MAX),
            ("tagcount:>=2 tag:3", 0b100),
            ("tag:=1,3", 0b101),
            ("工作区：＝３，１－２", 0b111),
            ("-tag:=2-4", u32::MAX),
            ("tag:1,3", 0b101),
            ("工作区：３、１，３", 0b101),
            ("tag:1,3 tag:2 -tag:4", 0b111),
            ("tag:1,31", (1 << 30) | 1),
            ("tag:1-3,5", 0b10111),
            ("工作区：１－３、５", 0b10111),
            ("tag:1-3,2-4,2 tag:6-7", 0b1101111),
            ("tag:2-3 -tag:4-6", 0b110),
            ("-tag:2-4", u32::MAX),
            ("-tag:1,3 is:hidden,urgent", u32::MAX),
        ] {
            assert_eq!(
                LiveFilter::parse(query).workspace_mask(1, true, 0),
                mask,
                "{query}"
            );
        }
    }

    #[test]
    fn grid_projects_only_the_alternatives_that_admit_each_window() {
        let active = 0b101;
        for (query, tags, expected) in [
            ("tag:current", 0b111, 0b101),
            ("tag:focused", 0b111, 0b110),
            ("tag:focused,1", 0b111, 0b111),
            ("tag:other,focused", 0b111, 0b110),
            ("工作区：聚焦 工作区：１", 0b111, 0b111),
            ("tag:focused", 0b1001, 0),
            ("-tag:focused", 0b1001, 0b1001),
            ("tag:other", 0b111, 0),
            ("tag:other,3", 0b111, 0b100),
            ("tag:other,3", 0b1010, 0b1010),
            ("工作区：当前、２", 0b111, 0b111),
            ("tag:current tag:2-3", 0b111, 0b111),
            ("-tag:other", 0b111, 0b111),
        ] {
            let filter = LiveFilter::parse(query);
            assert_eq!(
                tags & filter.workspace_mask(active, tags & active != 0, 0b110),
                expected,
                "{query}"
            );
        }
    }

    #[test]
    fn failing_metadata_avoids_text_work_and_text_only_avoids_metadata() {
        let fields = ["ΟΣ".repeat(200), "Éditor".into(), "Home".into()];
        let mut folded = [None, None, None];
        let (_, filter) = WindowFilter::ranked("title:οσ is:minimized").unwrap();
        assert!(
            !filter.matches(fields.each_ref().map(String::as_str), &mut folded, || Some(
                Location::default()
            ))
        );
        assert_eq!(folded, [None, None, None]);
        let (_, filter) = WindowFilter::ranked("title:οσ").unwrap();
        assert!(filter.matches(
            fields.each_ref().map(String::as_str),
            &mut folded,
            || panic!("text-only search read the monitor")
        ));
        assert!(folded[0].is_some());
        assert_eq!(folded[1..], [None, None]);
    }

    #[test]
    fn search_words_match_title_application_and_instance_without_case() {
        assert!(matches(
            "release notebook",
            "Release Checklist",
            "org.jwm.Notebook",
            "editor"
        ));
        assert!(matches("ÉTÉ", "Notes été", "Editor", ""));
        assert!(matches("work", "", "", "Workspace"));
        assert!(!matches(
            "release browser",
            "Release Checklist",
            "Notebook",
            "editor"
        ));
        assert!(matches("  ", "", "", ""));
    }

    #[test]
    fn application_filters_search_identity_without_matching_document_titles() {
        for query in ["app:editor", "application:EDITOR", "应用：Editor"] {
            assert!(
                matches(query, "Unrelated document", "org.Editor", "work"),
                "{query}"
            );
            assert!(
                matches(query, "Unrelated document", "", "Editor"),
                "{query}"
            );
            assert!(
                !matches(query, "Editor user guide", "Browser", "work"),
                "{query}"
            );
        }
        assert!(matches("-app:browser", "Browser manual", "Editor", "work"));
        assert!(!matches("-app:browser", "Notes", "Editor", "Browser"));
        assert!(matches(
            "应用：editor -应用：personal title:report",
            "Report",
            "Editor",
            "Work"
        ));
        assert!(!matches(
            "app:editor -app:personal",
            "Report",
            "Editor",
            "Personal"
        ));
        assert!(matches("app:editor app:work", "Report", "Editor", "Work"));
        assert!(matches(
            r#"app:"visual studio""#,
            "Report",
            "Visual Studio",
            ""
        ));
        assert!(!matches(
            r#"app:"visual studio""#,
            "Report",
            "Visual",
            "Studio"
        ));
        assert!(matches(r#""app:editor""#, "app:editor", "Browser", ""));
        for query in [
            "app:",
            "-application:",
            "应用：",
            "－应用：",
            r#"app:"unclosed"#,
        ] {
            assert!(!matches(query, "Editor", "Editor", "Work"), "{query}");
        }
    }

    #[test]
    fn live_and_ranked_application_filters_share_unicode_and_lazy_field_matching() {
        for query in [
            "app:café",
            "应用：cafe\u{301}",
            "-app:café",
            "app:editor -app:home",
        ] {
            let normalized = lowercase_key(query);
            let live = LiveFilter::parse(&normalized);
            let (_, ranked) = WindowFilter::ranked(&normalized).unwrap();
            for fields in [
                ["Café guide", "Browser", "Home"],
                ["Report", "CAFE\u{301}", "Work"],
                ["Report", "Editor", "work"],
            ] {
                assert_eq!(
                    live.matches(fields[0], fields[1], fields[2]),
                    ranked.matches(fields, &mut [None, None, None], || panic!(
                        "application text read location"
                    )),
                    "{query} on {fields:?}",
                );
            }
        }
        let (_, filter) = WindowFilter::ranked("app:editor -app:home").unwrap();
        let mut folded = [None, None, None];
        assert!(filter.matches(
            [&"ΟΣ".repeat(20_000), "Editor", "Work"],
            &mut folded,
            || panic!("application text read location")
        ));
        assert_eq!(
            folded[0], None,
            "identity filters must not lowercase the title"
        );
    }

    #[test]
    fn quoted_phrases_and_exclusions_stay_in_their_own_fields() {
        let check = |q| matches(q, "Draft: Q4 Plan", "org.Editor", "office");
        assert!(check(r#"TITLE:"q4 plan" -instance:home editor"#));
        assert!(check("类名：editor　标题：“Q4 Plan” －实例：草稿"));
        assert!(check(r#"-"plan org" -class:draft -title:office"#));
        assert!(!check(r#""plan org""#));
        assert!(!check(r#"-标题："q4 plan""#));
        assert!(!check("实例：Editor"));
        assert!(!check("-office"));
        assert!(!check("-is:unrecognized"));
    }

    #[test]
    fn live_fields_follow_updates_and_match_pre_folded_fields() {
        for query in [
            "title:ος -title:草稿",
            "类名：editor －实例：home",
            "报告 editor -草稿",
            "-class:browser",
            "-title:archive",
        ] {
            let filter = LiveFilter::parse(query);
            let terms = window_terms(query).unwrap();
            for fields @ [name, class, instance] in [
                ["ΟΣ 报告", "Editor", "work"],
                ["ΟΣ 报告 草稿", "Editor", "Home"],
                ["Editor", "Browser", "报告"],
                ["", "", ""],
            ] {
                let folded = fields.map(lowercase_key);
                assert_eq!(
                    filter.matches(name, class, instance),
                    terms.iter().all(|term| term.matches_text(&folded)),
                    "{query} on {fields:?}",
                );
            }
        }
    }

    #[test]
    fn fast_search_preserves_unicode_lowercase_mappings() {
        assert!(matches("标题：销售 -标题：草稿", "Q4 销售报告", "", ""));
        assert!(matches("标题：销售a", "Q4 销售A", "", ""));
        assert!(!matches("销售", "销İ售", "", ""));
        assert!(matches("title:sketchi -class:sky", "SKetchİ", "SKill", ""));
        assert!(!matches("title:sketching", "SKetchİng", "", ""));
        assert!(!matches("-class:sky", "title", "SKy", ""));
        assert!(matches("标题：项目 title:note", "项目 Note", "", ""));
        for n in [63, 64, 65] {
            let title = format!("{}A", "B".repeat(n - 1));
            assert!(matches("title:ba -title:ab", &title, "", ""));
            assert!(matches("title:ak", &format!("{title}K"), "", ""));
        }
        for n in [31, 32, 33] {
            let query = "a".repeat(n);
            assert!(matches(&query, &format!("中文{}", "A".repeat(n)), "", ""));
            assert!(!matches(&query, &"a".repeat(n - 1), "", ""));
        }
    }

    #[test]
    fn mixed_terms_and_accents_agree_with_full_lowercase() {
        let long_title = format!("{}销售A ÉTÉ", "B".repeat(65));
        for query in [
            "title:销售报告a",
            "title:a销售",
            "title:销售i",
            "title:销售k",
            "title:été",
            "-title:été",
            "title:å",
            "title:ÿ",
            "title:ß",
            "title:été title:销售a",
            "title:ος -title:a销售",
            "title:销售a -instance:été",
        ] {
            let filter = LiveFilter::parse(query);
            let terms = window_terms(query).unwrap();
            for name in [
                long_title.as_str(),
                "Q4 销售报告A",
                "A销售",
                "销售İ",
                "销售K",
                "销售A ÉTÉ",
                "Å Ÿ ẞ",
                "ΟΣ",
                "éTE",
                "Report",
            ] {
                let fields = [name, "Sales", "ÉTÉ"].map(lowercase_key);
                assert_eq!(
                    filter.matches(name, "Sales", "ÉTÉ"),
                    terms.iter().all(|term| term.matches_text(&fields)),
                    "{name:?} {query:?}"
                );
            }
        }
    }

    #[test]
    fn punctuation_can_be_searched_literally() {
        assert!(matches(
            "https://example.org 12:30",
            "12:30 https://example.org",
            "",
            ""
        ));
        assert!(matches(r#""-name" "class:ab""#, "class:ab -name", "", ""));
        assert!(matches("2026-05", "2026-05-01", "", ""));
        assert!(matches("title:1-3", "Batch 1-3", "", ""));
        assert!(matches(r#""tag:1-3""#, "tag:1-3", "", ""));
        assert!(matches(r#""tag:=1,3""#, "tag:=1,3", "", ""));
        assert!(matches("title:=1,3", "Plan=1,3", "", ""));
        assert!(matches("name=value", "Name=Value", "", ""));
        assert!(matches(r#""tagcount:2""#, "tagcount:2", "", ""));
        assert!(matches("title:tagcount:2", "tagcount:2", "", ""));
        assert!(matches("tagcounts:2", "TagCounts:2", "", ""));
        assert!(matches("title:one,two", "One,Two", "", ""));
        assert!(!matches("title:one,two", "Two", "", ""));
        assert!(matches("报告、草稿", "报告、草稿", "", ""));
    }

    #[test]
    fn unfinished_conditions_never_select_a_window() {
        for input in [
            "-",
            "－",
            "title:",
            "class: editor",
            "one -实例：",
            "- other",
            r#"-"missing"#,
            "标题：“报告",
            r#"""#,
            r#"" ""#,
            r#"-"two words"end"#,
        ] {
            assert!(window_terms(input).is_none(), "{input}");
            assert!(!matches(input, "one", "editor", "work"), "{input}");
        }
    }
}
