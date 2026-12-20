use super::{Kind, Result, SEARCH_QUERY_MAX_BYTES, TextIndexError};
use crate::store::{ReadingState, SearchMetadataFilter, normalize_search_tag};
use std::{borrow::Cow, ops::Range};

pub(super) struct Query<'a> {
    pub(super) text: Cow<'a, str>,
    pub(super) kind: Option<Kind>,
    pub(super) metadata: SearchMetadataFilter,
}

impl Query<'_> {
    pub(super) fn filters_metadata(&self) -> bool {
        self.metadata.collection.is_some()
            || self.metadata.reading_state.is_some()
            || self.metadata.has_annotation
    }

    pub(super) fn has_filters(&self) -> bool {
        self.kind.is_some() || self.filters_metadata() || !self.metadata.tags.is_empty()
    }
}

pub(super) fn parse(text: &str) -> Result<Query<'_>> {
    parse_with_limit(text, SEARCH_QUERY_MAX_BYTES)
}

pub(super) fn parse_with_limit(text: &str, max_bytes: usize) -> Result<Query<'_>> {
    if text.len() > max_bytes {
        return Err(TextIndexError::QueryTooLong);
    }
    let mut query = Query {
        text: Cow::Borrowed(text),
        kind: None,
        metadata: SearchMetadataFilter::default(),
    };
    let mut terms = Vec::new();
    let mut remaining = text.trim_start();
    while !remaining.is_empty() {
        let word = first_word(remaining);
        if let Some((field @ ("type" | "tag" | "collection" | "status" | "has"), _)) =
            word.split_once(':')
        {
            let (value, tail) = filter_value(&remaining[field.len() + 1..])?;
            match field {
                "type" if query.kind.is_none() => {
                    query.kind = Some(match value.as_str() {
                        "note" | "text" => Kind::Note,
                        "pdf" => Kind::Pdf,
                        "code" => Kind::Code,
                        "log" => Kind::Log,
                        _ => return Err(invalid("未知资料类型，可用 note、pdf、code、log。")),
                    });
                }
                "collection" if query.metadata.collection.is_none() => {
                    query.metadata.collection = Some(value);
                }
                "tag" => {
                    let tag =
                        normalize_search_tag(&value).ok_or_else(|| invalid("无效的标签。"))?;
                    if !query.metadata.tags.contains(&tag) {
                        query.metadata.tags.push(tag);
                    }
                }
                "status" if query.metadata.reading_state.is_none() => {
                    query.metadata.reading_state = Some(match value.as_str() {
                        "inbox" | "unread" => ReadingState::Inbox,
                        "reading" => ReadingState::Reading,
                        "organized" => ReadingState::Organized,
                        _ => {
                            return Err(invalid("未知阅读状态，可用 unread、reading、organized。"));
                        }
                    });
                }
                "has" if value == "annotation" && !query.metadata.has_annotation => {
                    query.metadata.has_annotation = true;
                }
                _ => return Err(invalid("过滤条件重复或无效。")),
            }
            remaining = tail.trim_start();
        } else {
            // Keep the original phrase quotes for the catalog's literal matcher.
            let term = quoted_term(remaining).unwrap_or(word);
            terms.push(term);
            remaining = remaining[term.len()..].trim_start();
        }
    }
    if query.has_filters() {
        query.text = Cow::Owned(terms.join(" "));
    }
    Ok(query)
}

fn first_word(text: &str) -> &str {
    &text[..text.find(char::is_whitespace).unwrap_or(text.len())]
}

fn quoted_term(text: &str) -> Option<&str> {
    text.strip_prefix('"')?;
    let (span, _) = quoted_spans(text)?.into_iter().next()?;
    let tail = &text[span.end..];
    (tail.is_empty() || tail.starts_with(char::is_whitespace)).then(|| &text[span])
}

fn filter_value(text: &str) -> Result<(String, &str)> {
    let mut value = String::new();
    if let Some(quoted) = text.strip_prefix('"') {
        let mut characters = quoted.char_indices();
        while let Some((offset, ch)) = characters.next() {
            match ch {
                '"' => {
                    let tail = &quoted[offset + 1..];
                    if !value.trim().is_empty()
                        && (tail.is_empty() || tail.starts_with(char::is_whitespace))
                    {
                        return Ok((value, tail));
                    }
                    break;
                }
                '\\' => match characters.next() {
                    Some((_, ch @ ('"' | '\\'))) => value.push(ch),
                    _ => return Err(invalid("过滤值中的反斜杠只能转义引号或反斜杠。")),
                },
                _ => value.push(ch),
            }
        }
    } else {
        let word = first_word(text);
        if !word.is_empty() {
            return Ok((word.to_owned(), &text[word.len()..]));
        }
    }
    Err(invalid("请输入过滤值，包含空格时请加双引号。"))
}

fn invalid(message: &'static str) -> TextIndexError {
    TextIndexError::InvalidFilter(message)
}

/// Balanced quoted spans retain every interior character as a literal constraint.
/// Malformed quotes leave the query on its ordinary literal path.
fn quoted_spans(text: &str) -> Option<Vec<(Range<usize>, String)>> {
    let mut spans = Vec::new();
    let mut start = None;
    let mut phrase = String::new();
    let mut escaped = false;
    for (at, ch) in text.char_indices() {
        if let Some(from) = start {
            if escaped {
                if !matches!(ch, '"' | '\\') {
                    return None;
                }
                phrase.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                if phrase.trim().is_empty() {
                    return None;
                }
                spans.push((from..at + 1, std::mem::take(&mut phrase)));
                start = None;
            } else {
                phrase.push(ch);
            }
        } else if ch == '"' {
            start = Some(at);
        }
    }
    start.is_none().then_some(spans)
}

pub(super) fn required_phrases(text: &str) -> Option<Vec<String>> {
    let mut phrases = Vec::new();
    for (_, phrase) in quoted_spans(text)? {
        let phrase = phrase.to_lowercase();
        if !phrases.contains(&phrase) {
            phrases.push(phrase);
        }
    }
    Some(phrases)
}

/// Recognize prose questions while retaining literal keyword and path searches.
pub(super) fn question_terms(text: &str) -> Option<Vec<String>> {
    let spans = quoted_spans(text)?;
    let mut outside = text.to_owned();
    for (span, _) in spans.iter().rev() {
        outside.replace_range(span.clone(), " ");
    }
    let question_with_slash_shorthand = outside.trim_end().ends_with(['?', '？'])
        && outside.split_whitespace().take(3).count() == 3;
    let coordinated_head = question_with_slash_shorthand && interrogative_slash_pair(&outside);
    if outside.contains('\\')
        || outside.contains("::")
        || outside.contains("://")
        || outside.trim_start().starts_with('/')
        || outside
            .split_whitespace()
            .enumerate()
            .any(|(position, word)| {
                word.trim_matches('/').contains('/')
                    && !compound_unit(word)
                    && !(position == 1 && coordinated_head)
                    && !(question_with_slash_shorthand && slash_shorthand(word))
            })
    {
        return None;
    }
    let folded = text.to_lowercase();
    let words = folded
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let outside = outside.to_lowercase();
    let cue_words = outside
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let first = cue_words.first().copied()?;
    let long_prose = outside.split_whitespace().count() >= 4;
    let english = (outside.split_whitespace().count() >= 3
        || (!spans.is_empty() && words.len() >= 2))
        && matches!(
            first,
            "what"
                | "how"
                | "why"
                | "when"
                | "where"
                | "which"
                | "who"
                | "is"
                | "are"
                | "was"
                | "were"
                | "has"
                | "have"
                | "do"
                | "does"
                | "did"
                | "can"
                | "could"
                | "should"
                | "would"
                | "will"
                | "describe"
                | "find"
                | "explain"
                | "give"
                | "name"
                | "list"
                | "show"
                | "identify"
                | "provide"
                | "locate"
                | "retrieve"
                | "obtain"
                | "tell"
        );
    let imperative = cue_words.len() >= 2
        && matches!(
            first,
            "describe"
                | "find"
                | "explain"
                | "give"
                | "name"
                | "list"
                | "show"
                | "identify"
                | "provide"
                | "locate"
                | "retrieve"
                | "obtain"
                | "tell"
                | "search"
        );
    let connective = long_prose
        && cue_words.iter().any(|word| {
            matches!(
                *word,
                "of" | "for"
                    | "from"
                    | "in"
                    | "on"
                    | "at"
                    | "to"
                    | "with"
                    | "by"
                    | "under"
                    | "between"
                    | "within"
                    | "during"
                    | "after"
                    | "before"
                    | "without"
                    | "into"
            )
        });
    let explicit_question = outside.trim_end().ends_with(['?', '？']) && words.len() >= 2;
    let embedded_interrogative = long_prose
        && cue_words.iter().any(|word| {
            matches!(
                *word,
                "what" | "how" | "why" | "when" | "where" | "which" | "who"
            )
        });
    let declarative_request = outside.split_whitespace().count() >= 6
        && cue_words.iter().any(|word| {
            matches!(
                *word,
                "is" | "was" | "were" | "are" | "has" | "have" | "had"
            )
        });
    let table_extremum = cue_words.iter().any(|word| {
        matches!(
            *word,
            "maximum" | "minimum" | "highest" | "lowest" | "largest" | "smallest"
        )
    }) && (cue_words
        .windows(2)
        .any(|pair| pair[0] == "table" && pair[1].parse::<u32>().is_ok())
        || cue_words.iter().any(|word| {
            word.strip_prefix("table")
                .is_some_and(|n| n.parse::<u32>().is_ok())
        }))
        || ["最大值", "最小值", "最高", "最低"]
            .iter()
            .any(|word| outside.contains(word))
            && outside.match_indices('表').any(|(offset, marker)| {
                outside[offset + marker.len()..]
                    .trim_start()
                    .starts_with(|ch: char| ch.is_ascii_digit())
            });
    let chinese = outside.chars().count() >= 6
        && ([
            "什么",
            "如何",
            "为什么",
            "怎么",
            "是否",
            "哪些",
            "怎样",
            "何时",
            "哪里",
            "为何",
            "能否",
        ]
        .iter()
        .any(|marker| outside.contains(marker))
            || (outside.trim_end().ends_with(['?', '？'])
                && outside
                    .chars()
                    .any(|ch| ('\u{3400}'..='\u{9fff}').contains(&ch))));
    if !english
        && !imperative
        && !connective
        && !explicit_question
        && !embedded_interrogative
        && !declarative_request
        && !table_extremum
        && !chinese
    {
        return None;
    }
    let mut terms = Vec::new();
    for word in words {
        if matches!(
            word,
            "a" | "an"
                | "the"
                | "of"
                | "in"
                | "on"
                | "at"
                | "to"
                | "for"
                | "from"
                | "by"
                | "with"
                | "and"
                | "or"
                | "as"
                | "is"
                | "are"
                | "was"
                | "were"
                | "be"
                | "been"
                | "being"
                | "have"
                | "has"
                | "had"
                | "do"
                | "does"
                | "did"
                | "would"
                | "could"
                | "should"
                | "can"
                | "may"
                | "must"
                | "what"
                | "how"
                | "why"
                | "where"
                | "when"
                | "which"
                | "there"
                | "their"
                | "this"
                | "that"
                | "these"
                | "those"
                | "it"
                | "its"
                | "any"
                | "all"
                | "about"
                | "than"
                | "then"
                | "they"
                | "them"
                | "i"
                | "we"
                | "you"
                | "into"
                | "under"
                | "other"
                | "some"
                | "known"
                | "possible"
        ) {
            continue;
        }
        let characters = word.chars().collect::<Vec<_>>();
        let has_han = characters
            .iter()
            .any(|ch| ('\u{3400}'..='\u{9fff}').contains(ch));
        if (!has_han && characters.len() < 3) || (has_han && characters.len() < 2) {
            continue;
        }
        let parts = if chinese && has_han {
            if characters.len() == 2 {
                vec![word.to_owned()]
            } else {
                characters
                    .windows(3)
                    .map(|chars| chars.iter().collect::<String>())
                    .collect()
            }
        } else {
            vec![word.to_owned()]
        };
        for part in parts {
            if !terms.contains(&part) {
                terms.push(part);
            }
        }
    }
    (!terms.is_empty()).then_some(terms)
}

fn interrogative_slash_pair(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let (Some(cue), Some(pair), Some(auxiliary), Some(_)) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return false;
    };
    if !["which", "what"]
        .iter()
        .any(|word| cue.eq_ignore_ascii_case(word))
        || ![
            "is", "are", "was", "were", "do", "does", "did", "can", "could", "will",
        ]
        .iter()
        .any(|word| auxiliary.eq_ignore_ascii_case(word))
    {
        return false;
    }
    // A coordinated noun at the head of a question has a determiner and
    // a following auxiliary. File extensions and nested paths stay literal.
    let pair = pair.trim_matches(['(', ')', '[', ']']);
    let plain_word =
        |word: &str| word.len() >= 4 && word.bytes().all(|ch| ch.is_ascii_alphabetic());
    pair.split_once('/')
        .is_some_and(|(left, right)| plain_word(left) && plain_word(right))
}

fn slash_shorthand(word: &str) -> bool {
    let word = word.trim_matches(['(', ')', '[', ']', ',', '.', '?', '？']);
    let word = word.to_ascii_lowercase();
    let Some((left, right)) = word.split_once('/') else {
        return false;
    };
    matches!(
        (left, right),
        ("best", "worst")
            | ("worst", "best")
            | ("highest", "lowest")
            | ("lowest", "highest")
            | ("yes", "no")
            | ("pros", "cons")
            | ("train", "test")
            | ("training", "testing")
            | ("precision", "recall")
            | ("input", "output")
            | ("read", "write")
            | ("and", "or")
    )
}

fn compound_unit(word: &str) -> bool {
    let Some((numerator, denominator)) = word
        .trim_end_matches([',', '.', '?', '!', ';', ':'])
        .strip_prefix('(')
        .and_then(|unit| unit.strip_suffix(')'))
        .and_then(|unit| unit.split_once('/'))
    else {
        return false;
    };
    let symbols = [
        "V", "mV", "A", "mA", "W", "kW", "N", "Pa", "kPa", "m", "m²", "m³", "mm", "cm", "km", "s",
        "ms", "h", "kg", "g", "L", "mL",
    ];
    symbols.contains(&numerator) && symbols.contains(&denominator)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_quotes_require_literal_spans_with_independent_prose_cues() {
        let query = r#"What was named "The Nova" in their honor?"#;
        assert!(question_terms(query).is_some());
        assert_eq!(required_phrases(query), Some(vec!["the nova".into()]));
        assert!(question_terms("What is NovaNet").is_some());
        assert!(question_terms("Name a common protocol.").is_some());
        assert!(question_terms("Explain recovery").is_some());
        assert_eq!(
            required_phrases(r#"Why is the group called "Alpha?""#),
            Some(vec!["alpha?".into()])
        );
        assert_eq!(
            required_phrases(r#"What does "A\"B" label?"#),
            Some(vec!["a\"b".into()])
        );
        for literal in [
            r#""How does recovery work?""#,
            r#""What is NovaNet""#,
            r#""事务如何恢复""#,
            r#"资料 "事务如何恢复" 记录"#,
            r#"The group is called what?""#,
        ] {
            assert!(question_terms(literal).is_none(), "{literal}");
        }
        assert!(required_phrases(r#"What does "an unclosed phrase mean?"#).is_none());
        let typed = parse(r#"type:note What does "A\"B  C" mean?"#).unwrap();
        assert_eq!(required_phrases(&typed.text), Some(vec!["a\"b  c".into()]));
    }

    #[test]
    fn natural_questions_preserve_keyword_paths_and_explicit_phrases() {
        assert_eq!(
            question_terms("How does a journal recover transactions?"),
            Some(vec![
                "journal".into(),
                "recover".into(),
                "transactions".into()
            ])
        );
        assert!(question_terms("程序意外掉电后如何恢复事务？").is_some());
        assert!(question_terms("事务恢复可以使用检查点吗？").is_some());
        assert!(question_terms("Effects of heating on thin composite plates").is_some());
        assert!(question_terms("Flow in /slip flow/ channels").is_some());
        assert!(question_terms("What gain (V/V) is given in Table 1?").is_some());
        assert!(question_terms("Table 1 maximum gain").is_some());
        assert!(question_terms("表1增益最大值").is_some());
        assert!(question_terms("Journal recovery?").is_some());
        for literal in [
            "journal recover transactions",
            "what.rs",
            "how::recover()",
            "how/to/recover.md",
            "how/to/recover/notes.md",
            "Flow changes in source/report.md",
            "What changes in (src/lib.rs)?",
            "\"How does the journal recover?\"",
            "How long",
            "journal recovery and transactions",
        ] {
            assert!(question_terms(literal).is_none(), "{literal}");
        }
    }

    #[test]
    fn slash_shorthand_in_questions_retains_the_prose_route() {
        let terms =
            question_terms("What discourse relations does it work best/worst for?").unwrap();
        assert!(terms.iter().any(|term| term == "discourse"));
        assert!(terms.iter().any(|term| term == "best"));
        assert!(terms.iter().any(|term| term == "worst"));
        assert!(question_terms("What is the train/test split?").is_some());
        assert!(question_terms("What precision/recall was reported?").is_some());
        assert_eq!(
            question_terms("Which models/frameworks do they compare to?"),
            Some(vec!["models".into(), "frameworks".into(), "compare".into()])
        );
        assert!(question_terms("What licenses/notices are included?").is_some());
        assert!(question_terms("best/worst").is_none());
        assert!(question_terms("models/frameworks").is_none());
        assert!(question_terms("Which reports/leases.csv were added?").is_none());
        assert!(question_terms("What changed in reports/archives?").is_none());
        assert!(question_terms("Which modules/inputs are in reports/archives?").is_none());
        assert!(question_terms("What changed in src/report?").is_none());
        assert!(question_terms("What changed in diagnostics/best/worst?").is_none());
        assert!(question_terms("What changed in /usr/report?").is_none());
    }

    #[test]
    fn reads_filters_without_changing_literals_or_quoted_phrases() {
        let query = parse(
            r#" collection:"接触 \"约束\"" "contact constraint" type:code crate::member status:unread tag:Lab tag:中文 tag:lab has:annotation "#,
        )
        .unwrap();
        assert_eq!(query.text, r#""contact constraint" crate::member"#);
        assert_eq!(query.kind, Some(Kind::Code));
        assert_eq!(query.metadata.collection.as_deref(), Some("接触 \"约束\""));
        assert_eq!(query.metadata.reading_state, Some(ReadingState::Inbox));
        assert!(query.metadata.has_annotation);
        assert_eq!(query.metadata.tags, ["lab", "中文"]);
        let original = r#"  "type:pdf status:reading" playlist-pos std::io  "#;
        let query = parse(original).unwrap();
        assert_eq!(query.text, original);
        assert!(!query.has_filters());
        assert_eq!(parse("type:log").unwrap().text, "");
    }

    #[test]
    fn rejects_invalid_and_duplicate_filters() {
        for value in [
            "type:",
            "type:code type:pdf",
            "type:video",
            "has:flag",
            "status:later",
            "collection:\"unterminated",
            "collection:\"quoted\"suffix",
        ] {
            assert!(
                matches!(parse(value), Err(TextIndexError::InvalidFilter(_))),
                "{value}"
            );
        }
    }
}
