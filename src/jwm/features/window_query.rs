//! Window search syntax shared by the launcher and the three live pickers.
//! Parse once per edit, before walking any windows. An incomplete condition
//! must not silently broaden the selection when the user releases Alt.

mod location;

use super::search_terms::lowercase_key;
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
    Tag,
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
        _ => return false, // Location predicates never search a title.
    };
    found != excluded
}

fn window_field(key: &str) -> Option<WindowField> {
    match key {
        "title" | "标题" => Some(WindowField::Title),
        "class" | "类名" => Some(WindowField::Class),
        "instance" | "实例" => Some(WindowField::Instance),
        "tag" | "标签" | "工作区" => Some(WindowField::Tag),
        "screen" | "屏幕" => Some(WindowField::Screen),
        "is" | "状态" => Some(WindowField::State),
        _ => None,
    }
}

pub(super) fn window_terms(input: &str) -> Option<Vec<WindowTerm<'_>>> {
    super::search_terms::parse(input, window_field)
}

/// Give an empty launcher list a useful example without guessing from a
/// substring of a quoted title. A trailing colon is an unfinished value.
pub(super) fn filter_hint(needle: &str) -> Option<String> {
    let completed;
    let input = if needle.ends_with([':', '：']) {
        completed = format!("{needle}?");
        &completed
    } else {
        needle
    };
    // Preserve the spelling of this field alone. A quoted title or
    // another term in a different language must not change its examples.
    let terms = super::search_terms::parse(input, |key| {
        window_field(key).map(|field| (field, !key.is_ascii()))
    })?;
    terms.into_iter().find_map(|term| {
        let (field, chinese) = term.field?;
        location::hint(
            WindowTerm {
                field: Some(field),
                value: term.value,
                excluded: term.excluded,
                quoted: term.quoted,
            },
            chinese,
        )
    })
}

// Lowercase and canonical composition can also produce ASCII from
// non-ASCII input. In addition to İ and K, two punctuation marks
// normalize to ASCII semicolon and backtick.
fn may_fold_to_ascii(field: &str) -> bool {
    field.contains('İ')
        || field.contains('K')
        || field.contains('\u{037e}')
        || field.contains('\u{1fef}')
}

// CJK compatibility ideographs can normalize to ordinary Han. Check
// the two UTF-8 lead bytes first, so a long Han title stays a byte search.
fn may_fold_to_han(field: &str) -> bool {
    let bytes = field.as_bytes();
    memchr::memchr2(0xef, 0xf0, bytes).is_some()
        && field.contains(|ch| matches!(ch, '\u{f900}'..='\u{faff}' | '\u{2f800}'..='\u{2fa1f}'))
}

// U+0300..U+036F contains the combining marks that can compose with
// ASCII letters. Another mark can intervene before canonical reordering.
fn may_compose_latin(bytes: &[u8]) -> bool {
    memchr::memchr2(0xcc, 0xcd, bytes).is_some()
}

fn is_han(ch: char) -> bool {
    matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}')
}

const MAX_SCAN_BYTES: usize = 32;
const LATIN1_LEAD: u8 = 0xc3;

// For this Latin-1 range, every scalar that lowercases to the target
// starts with UTF-8 byte 0xC3. Exclude å, which can also come from Å.
fn needs_latin1_byte(ch: char) -> bool {
    ('à'..='þ').contains(&ch) && ch != 'å'
}

#[derive(Debug)]
enum Lookup {
    Long,
    Ascii,
    Han,
    AsciiAndHan,
    Latin1,
    Unicode,
}

impl Lookup {
    fn new(needle: &str) -> Self {
        // Bound the cost of byte comparisons with repeated prefixes.
        if !(1..=MAX_SCAN_BYTES).contains(&needle.len()) {
            return Self::Long;
        }
        if needle.is_ascii() {
            return Self::Ascii;
        }
        if needle.chars().all(is_han) {
            return Self::Han;
        }
        if needle.chars().all(|ch| ch.is_ascii() || is_han(ch)) {
            return Self::AsciiAndHan;
        }
        if needle.chars().any(needs_latin1_byte) {
            return Self::Latin1;
        }
        Self::Unicode
    }
}

// The parser's quoted flag is no longer needed here. Classify each
// borrowed value once per edit, keeping the live term compact.
#[derive(Debug)]
struct LiveTerm<'a> {
    field: Option<WindowField>,
    excluded: bool,
    value: &'a str,
    lookup: Lookup,
    may_have_ascii_alias: bool,
}

impl LiveTerm<'_> {
    fn contains(&self, field: &str, folded: &mut Option<String>) -> bool {
        let needle = self.value;
        if field.is_empty() {
            return false;
        }
        if let Some(text) = folded {
            return text.contains(needle);
        }
        let bytes = field.as_bytes();
        if !matches!(self.lookup, Lookup::Ascii | Lookup::Long) && field.is_ascii() {
            return false;
        }
        match self.lookup {
            Lookup::Han => {
                if field.contains(needle) {
                    return true;
                }
                if !may_fold_to_han(field) {
                    return false;
                }
            }
            Lookup::Ascii | Lookup::AsciiAndHan => {
                let pattern = needle.as_bytes();
                let last = pattern.len() - 1;
                // On long names, rule out either endpoint in bulk before
                // allocating. Use bulk lowercase for long ASCII runs to bound
                // the cost of checking repeated prefixes.
                let longer = bytes.len() > 64;
                let missing =
                    |ch: u8| memchr::memchr2(ch, ch.to_ascii_uppercase(), bytes).is_none();
                let found = if longer && (missing(pattern[0]) || missing(pattern[last])) {
                    None
                } else if longer && field.is_ascii() {
                    return folded
                        .get_or_insert_with(|| field.to_ascii_lowercase())
                        .contains(needle);
                } else {
                    bytes.windows(pattern.len()).position(|part| {
                        part[0].to_ascii_lowercase() == pattern[0]
                            && part[last].to_ascii_lowercase() == pattern[last]
                            && part[1..].eq_ignore_ascii_case(&pattern[1..])
                    })
                };
                if let Some(at) = found {
                    // A mark after the last ASCII letter can remove a match
                    // (Cafe + acute). Check the composed field in that case.
                    let tail = &bytes[at + pattern.len()..];
                    if tail.first().is_none_or(u8::is_ascii) || !may_compose_latin(tail) {
                        return true;
                    }
                } else {
                    let alias = (self.may_have_ascii_alias
                        && !field.is_ascii()
                        && may_fold_to_ascii(field))
                        || (matches!(self.lookup, Lookup::AsciiAndHan) && may_fold_to_han(field));
                    if !alias {
                        return false;
                    }
                }
            }
            // A decomposed Latin letter can compose even in the absence
            // of a Latin-1 scalar. All its accents start with CC or CD.
            Lookup::Latin1 if memchr::memchr3(LATIN1_LEAD, 0xcc, 0xcd, bytes).is_none() => {
                return false;
            }
            _ => {}
        }
        // Cache the entire original field's lowercase form so contextual
        // mappings such as Greek final sigma retain their surroundings.
        folded
            .get_or_insert_with(|| lowercase_key(field))
            .contains(needle)
    }
}

/// Keep metadata separate from text so even a condition at the end of
/// a query can rule out a client before any title is scanned or allocated.
#[derive(Default)]
pub(super) struct WindowFilter<'a> {
    conditions: smallvec::SmallVec<[Condition; 2]>,
    text: Vec<LiveTerm<'a>>,
}

impl<'a> WindowFilter<'a> {
    fn push(&mut self, term: WindowTerm<'a>) -> Option<()> {
        if matches!(
            term.field,
            Some(WindowField::Tag | WindowField::Screen | WindowField::State)
        ) {
            self.conditions.push(Condition::parse(term)?);
        } else {
            self.text.push(LiveTerm {
                field: term.field,
                excluded: term.excluded,
                value: term.value,
                lookup: Lookup::new(term.value),
                may_have_ascii_alias: term.value.len() <= MAX_SCAN_BYTES
                    && term.value.contains(['i', 'k', ';', '`']),
            });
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
    pub(super) fn workspace_mask(&self) -> u32 {
        let Some(filter) = &self.filter else { return 0 };
        let requested = filter
            .conditions
            .iter()
            .fold(0, |mask, condition| mask | condition.requested_tags());
        if requested == 0 { u32::MAX } else { requested }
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
            ("is:m", "Try is:minimized   or is:maximized"),
            ("title:notes -is:f", "Try -is:floating   or -is:fullscreen"),
            ("状态：最", "Try 状态：最小化   or 状态：最大化"),
            ("-状态：画", "Try -状态：画中画"),
            ("-屏幕：当", "Try -屏幕：当前"),
            ("标题：浮动 -screen:o", "Try -screen:other"),
            (
                "-is:urgent,m",
                "Try -is:urgent,minimized   or -is:urgent,maximized",
            ),
            ("状态：紧急，画", "Try 状态：紧急，画中画"),
            ("-屏幕：０、当", "Try -屏幕：０、当前"),
            ("tag:1,", "Try tag:1,2   or tag:1,3"),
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
            r#""is:urgent,""#,
            "tag:3",
            "screen:0",
            "https:",
        ] {
            assert_eq!(filter_hint(literal), None, "{literal}");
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
            flags: WindowFlags::FLOATING | WindowFlags::URGENT | WindowFlags::MAXIMIZED,
            ..Default::default()
        };
        for (query, expected) in [
            ("screen:１２ tag:2 tag:３ -is:sticky is:visible", true),
            ("tag:1,2 screen:current,12 is:sticky,minimized,urgent", true),
            ("工作区：１、３ 屏幕：当前，１２ 状态：平铺、最大化", true),
            ("tag:2,4 tag:3 is:tiled,hidden", false),
            ("tag:1,2 tag:1", false),
            ("tag:1,4", false),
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
    fn invalid_alternatives_cancel_the_entire_group_even_when_excluded() {
        for term in [
            "is:urgent,",
            "is:urgent,unknown",
            "is:hidden,,visible",
            "状态：紧急， 最小化",
            "tag:,2",
            "tag:1,0",
            "tag:1,32",
            "工作区：２、",
            "screen:,current",
            "screen:0,",
            "screen:other,-1",
            "屏幕：当前，２１４７４８３６４８",
        ] {
            for sign in ["", "-"] {
                let query = format!("title:report {sign}{term}");
                let live = LiveFilter::parse(&query);
                assert!(live.filter.is_none(), "{query}");
                assert_eq!(live.workspace_mask(), 0, "{query}");
                assert!(WindowFilter::ranked(&query).is_none(), "{query}");
            }
        }
    }

    #[test]
    fn workspace_grid_limits_copies_to_positive_tag_choices() {
        for (query, mask) in [
            ("tag:1,3", 0b101),
            ("工作区：３、１，３", 0b101),
            ("tag:1,3 tag:2 -tag:4", 0b111),
            ("tag:1,31", (1 << 30) | 1),
            ("-tag:1,3 is:hidden,urgent", u32::MAX),
        ] {
            assert_eq!(LiveFilter::parse(query).workspace_mask(), mask, "{query}");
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
        // Keep the fast-path exceptions in sync with Rust's Unicode tables.
        for ch in '\0'..=char::MAX {
            for lower in ch.to_lowercase() {
                if !ch.is_ascii() && lower.is_ascii() {
                    assert!(may_fold_to_ascii(ch.encode_utf8(&mut [0; 4])), "{ch:?}");
                }
                if needs_latin1_byte(lower) {
                    assert_eq!(
                        ch.encode_utf8(&mut [0; 4]).as_bytes()[0],
                        LATIN1_LEAD,
                        "{ch:?}"
                    );
                }
                if is_han(ch) || is_han(lower) {
                    assert_eq!(ch, lower);
                }
            }
        }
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
