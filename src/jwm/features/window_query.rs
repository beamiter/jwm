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
        self.matches_field(|index| fields[index].contains(self.value))
    }

    fn matches_field(&self, mut contains: impl FnMut(usize) -> bool) -> bool {
        let found = match self.field {
            None => (0..3).any(contains),
            Some(WindowField::Title) => contains(0),
            Some(WindowField::Class) => contains(1),
            Some(WindowField::Instance) => contains(2),
            _ => return false, // Location predicates belong to the launcher.
        };
        found != self.excluded
    }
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

fn contains_term(field: &str, folded: &mut Option<String>, needle: &str) -> bool {
    if field.is_empty() {
        return false;
    }
    if let Some(text) = folded {
        return text.contains(needle);
    }
    // Queries arrive lowercase and nonempty. Bound the cost of checking
    // repeated prefixes and use the standard search for longer terms.
    // Rust can lowercase long ASCII fields in bulk faster than a byte scan.
    // Sample only the prefix to avoid a second full pass over long titles.
    if (1..=32).contains(&needle.len()) && (field.len() <= 64 || !field.as_bytes()[..64].is_ascii())
    {
        if needle.is_ascii() {
            let bytes = needle.as_bytes();
            // Reject both ends before comparing a common prefix byte by byte.
            let last = bytes.len() - 1;
            if field.as_bytes().windows(bytes.len()).any(|window| {
                window[0].to_ascii_lowercase() == bytes[0]
                    && window[last].to_ascii_lowercase() == bytes[last]
                    && window[1..].eq_ignore_ascii_case(&bytes[1..])
            }) {
                return true;
            }
            if field.is_ascii() || !may_fold_to_ascii(field) {
                return false;
            }
        } else if field.is_ascii() {
            return false;
        } else if needle.chars().all(is_han) {
            // Unicode lowercase never creates, removes or changes these ideographs.
            return field.contains(needle);
        }
    }
    // Keep contextual lowercase (such as Greek final sigma) by folding
    // the whole original field and caching it only for this candidate.
    folded
        .get_or_insert_with(|| field.to_lowercase())
        .contains(needle)
}

pub(super) struct TextFilter<'a>(Option<Vec<WindowTerm<'a>>>);

impl<'a> TextFilter<'a> {
    pub(super) fn parse(lowercase_query: &'a str) -> Self {
        Self(window_terms(lowercase_query))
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
            term.matches_field(|i| contains_term(fields[i], &mut folded[i], term.value))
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
