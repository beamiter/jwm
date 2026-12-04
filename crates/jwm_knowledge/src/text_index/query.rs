use super::{Kind, Result, SEARCH_QUERY_MAX_BYTES, TextIndexError};
use crate::store::{ReadingState, SearchMetadataFilter, normalize_search_tag};
use std::borrow::Cow;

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
    if text.len() > SEARCH_QUERY_MAX_BYTES {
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
    let (phrase, tail) = text.strip_prefix('"')?.split_once('"')?;
    (!phrase.trim().is_empty() && (tail.is_empty() || tail.starts_with(char::is_whitespace)))
        .then(|| &text[..phrase.len() + 2])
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

#[cfg(test)]
mod tests {
    use super::*;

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
