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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowTerm<'a> {
    pub(super) field: Option<WindowField>,
    pub(super) value: &'a str,
    pub(super) excluded: bool,
    pub(super) quoted: bool,
}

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

/// Leave unknown prefixes intact, including URLs and times. A quoted term
/// may contain a literal field name, leading minus, or whitespace.
fn field_prefix(input: &str) -> Option<(WindowField, &str)> {
    let end = input.find(|c: char| c.is_whitespace() || matches!(c, ':' | '：'))?;
    let key = match &input[..end] {
        "title" | "标题" => WindowField::Title,
        "class" | "类名" => WindowField::Class,
        "instance" | "实例" => WindowField::Instance,
        "tag" | "标签" | "工作区" => WindowField::Tag,
        "screen" | "屏幕" => WindowField::Screen,
        "is" | "状态" => WindowField::State,
        _ => return None,
    };
    Some((key, input[end..].strip_prefix([':', '：'])?))
}

pub(super) fn window_terms(mut input: &str) -> Option<Vec<WindowTerm<'_>>> {
    let mut terms = Vec::new();
    loop {
        input = input.trim_start();
        if input.is_empty() {
            return Some(terms);
        }
        let excluded = input.strip_prefix(['-', '－']);
        input = excluded.unwrap_or(input);
        let (field, remaining) = match field_prefix(input) {
            Some((field, rest)) => (Some(field), rest),
            None => (None, input),
        };
        input = remaining;
        let mut chars = input.chars();
        let closing = match chars.next()? {
            '"' => Some('"'),
            '“' => Some('”'),
            _ => None,
        };
        let (value, rest) = if let Some(close) = closing {
            let (value, rest) = chars.as_str().split_once(close)?;
            if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                return None;
            }
            (value, rest)
        } else {
            input.split_at(input.find(char::is_whitespace).unwrap_or(input.len()))
        };
        if value.trim().is_empty() {
            return None;
        }
        terms.push(WindowTerm {
            field,
            value,
            excluded: excluded.is_some(),
            quoted: closing.is_some(),
        });
        input = rest;
    }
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
        // A class-only filter should never lowercase a long document title.
        // Cache each field only for this live candidate so edits to a window
        // take effect on the next search or release.
        let fields = [name, class, instance];
        let mut folded = [None, None, None];
        terms.iter().all(|term| {
            term.matches_field(|index| {
                let field = fields[index];
                !field.is_empty()
                    && folded[index]
                        .get_or_insert_with(|| field.to_lowercase())
                        .contains(term.value)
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
