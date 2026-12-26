//! Window search syntax shared by the launcher and the three live pickers.
//! Parse once per edit, before walking any windows. An incomplete condition
//! must not silently broaden the selection when the user releases Alt.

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
        _ => return false, // Location predicates belong to the launcher.
    };
    found != excluded
}

pub(super) fn window_terms(input: &str) -> Option<Vec<WindowTerm<'_>>> {
    super::search_terms::parse(input, |key| match key {
        "title" | "标题" => Some(WindowField::Title),
        "class" | "类名" => Some(WindowField::Class),
        "instance" | "实例" => Some(WindowField::Instance),
        "tag" | "标签" | "工作区" => Some(WindowField::Tag),
        "screen" | "屏幕" => Some(WindowField::Screen),
        "is" | "状态" => Some(WindowField::State),
        _ => None,
    })
}

// Full Unicode lowercase can turn two non-ASCII scalars into ASCII
// letters: İ becomes i plus a combining dot, and K becomes k.
fn may_fold_to_ascii(field: &str) -> bool {
    field.contains('İ') || field.contains('K')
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
struct LiveTerm<'a> {
    field: Option<WindowField>,
    excluded: bool,
    value: &'a str,
    lookup: Lookup,
    has_i_or_k: bool,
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
        if !matches!(self.lookup, Lookup::Ascii | Lookup::Long) && field.is_ascii() {
            return false;
        }
        match self.lookup {
            Lookup::Han => return field.contains(needle),
            // Han bytes are unchanged by ASCII folding. Keep the faster
            // bulk lowercase path for long fields with an ASCII prefix.
            Lookup::AsciiAndHan | Lookup::Ascii
                if field.len() <= 64 || !field.as_bytes()[..64].is_ascii() =>
            {
                let bytes = needle.as_bytes();
                let last = bytes.len() - 1;
                if field.as_bytes().windows(bytes.len()).any(|window| {
                    window[0].to_ascii_lowercase() == bytes[0]
                        && window[last].to_ascii_lowercase() == bytes[last]
                        && window[1..].eq_ignore_ascii_case(&bytes[1..])
                }) {
                    return true;
                }
                // Only a query containing i or k can match one of the
                // exceptional non-ASCII mappings after a byte-level miss.
                if !self.has_i_or_k || field.is_ascii() || !may_fold_to_ascii(field) {
                    return false;
                }
            }
            Lookup::Latin1 if !field.as_bytes().contains(&LATIN1_LEAD) => return false,
            _ => {}
        }
        // Cache the entire original field's lowercase form so contextual
        // mappings such as Greek final sigma retain their surroundings.
        folded
            .get_or_insert_with(|| field.to_lowercase())
            .contains(needle)
    }
}

pub(super) struct TextFilter<'a>(Option<Vec<LiveTerm<'a>>>);

impl<'a> TextFilter<'a> {
    pub(super) fn parse(lowercase_query: &'a str) -> Self {
        Self(window_terms(lowercase_query).map(|terms| {
            terms
                .into_iter()
                .map(|term| LiveTerm {
                    field: term.field,
                    excluded: term.excluded,
                    value: term.value,
                    lookup: Lookup::new(term.value),
                    has_i_or_k: term.value.len() <= MAX_SCAN_BYTES
                        && term.value.contains(['i', 'k']),
                })
                .collect()
        }))
    }

    pub(super) fn matches(&self, name: &str, class: &str, instance: &str) -> bool {
        let Some(terms) = &self.0 else {
            return false;
        };
        if terms.is_empty() {
            return true;
        }
        let fields = [name, class, instance];
        let mut folded = [None, None, None];
        terms.iter().all(|term| {
            matches_field(term.field, term.excluded, |i| {
                term.contains(fields[i], &mut folded[i])
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(input: &str, name: &str, class: &str, instance: &str) -> bool {
        TextFilter::parse(&input.to_lowercase()).matches(name, class, instance)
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
        assert!(!check("-is:minimized"));
    }

    #[test]
    fn live_fields_follow_updates_and_match_pre_folded_fields() {
        for query in [
            "title:ος -title:草稿",
            "类名：editor －实例：home",
            "报告 editor -草稿",
            "-class:browser",
            "-tag:2",
        ] {
            let filter = TextFilter::parse(query);
            let terms = window_terms(query).unwrap();
            for fields @ [name, class, instance] in [
                ["ΟΣ 报告", "Editor", "work"],
                ["ΟΣ 报告 草稿", "Editor", "Home"],
                ["Editor", "Browser", "报告"],
                ["", "", ""],
            ] {
                let folded = fields.map(str::to_lowercase);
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
            let filter = TextFilter::parse(query);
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
                let fields = [name, "Sales", "ÉTÉ"].map(str::to_lowercase);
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
