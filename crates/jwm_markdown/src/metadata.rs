//! Portable Markdown tag metadata used by Notes and the Knowledge catalog.

use std::collections::HashMap;

pub const TAG_PREFIX: &str = "<!-- jwm-tags: ";

/// Return original byte spans outside fenced or inline code.
pub fn outside_code_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut fence = None;
    let mut offset = 0;
    let mut inline = 0;
    let mut runs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut position = 0;
    while position < text.len() {
        if text.as_bytes()[position] == b'`' {
            let count = text.as_bytes()[position..]
                .iter()
                .take_while(|byte| **byte == b'`')
                .count();
            runs.entry(count).or_default().push(position);
            position += count;
        } else {
            position += 1;
        }
    }
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.as_bytes().first().copied();
        let count = marker
            .map(|marker| trimmed.bytes().take_while(|b| *b == marker).count())
            .unwrap_or(0);
        if indent <= 3
            && matches!(marker, Some(b'`' | b'~'))
            && count >= 3
            && (inline == 0 || fence.is_some())
        {
            if let Some((character, length)) = fence {
                if marker == Some(character)
                    && count >= length
                    && trimmed[count..].trim().is_empty()
                {
                    fence = None;
                }
            } else if inline == 0 {
                fence = Some((marker.unwrap(), count));
            }
            offset += line.len();
            continue;
        }
        if fence.is_none() {
            let mut start = 0;
            let mut index = 0;
            while index < line.len() {
                if line.as_bytes()[index] == b'`' {
                    let count = line.as_bytes()[index..]
                        .iter()
                        .take_while(|b| **b == b'`')
                        .count();
                    if inline == 0 {
                        let has_close = runs.get(&count).is_some_and(|positions| {
                            positions.last().is_some_and(|last| *last > offset + index)
                        });
                        if !has_close {
                            index += count;
                            continue;
                        }
                        if start < index {
                            spans.push(offset + start..offset + index);
                        }
                        inline = count;
                    } else if count == inline {
                        inline = 0;
                    }
                    index += count;
                    start = index;
                } else {
                    index += 1;
                }
            }
            if inline == 0 && start < line.len() {
                spans.push(offset + start..offset + line.len());
            }
        }
        offset += line.len();
    }
    spans
}

/// Portable tag metadata lives on standalone Markdown comment lines.
pub fn tags(text: &str) -> std::collections::BTreeSet<String> {
    if !text.contains(TAG_PREFIX) {
        return std::collections::BTreeSet::new();
    }
    let spans = outside_code_spans(text);
    let mut result = std::collections::BTreeSet::new();
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(value) = line
            .strip_prefix(TAG_PREFIX)
            .and_then(|line| line.strip_suffix(" -->"))
        {
            let index = spans.partition_point(|span| span.end <= offset);
            if spans
                .get(index)
                .is_some_and(|span| span.start <= offset && span.end >= offset + line.len())
            {
                let values: Vec<_> = value.split(',').map(str::trim).take(65).collect();
                if values.len() <= 64
                    && values
                        .iter()
                        .all(|tag| tag.chars().count() <= 64 && valid_tag(tag))
                {
                    result.extend(values.into_iter().map(str::to_lowercase));
                    if result.len() > 64 {
                        return std::collections::BTreeSet::new();
                    }
                }
            }
        }
        offset += raw.len();
    }
    result
}

/// Validates a tag name, allowing the additional characters from Unicode lowercasing.
pub fn valid_tag(tag: &str) -> bool {
    // Search queries are already lowercase. Unicode casing can expand a
    // 64-character source name, so validate the normalized form separately.
    !tag.is_empty()
        && tag.chars().count() <= 128
        && tag.chars().all(|character| {
            character.is_alphanumeric()
                || matches!(character, '\u{0300}'..='\u{036f}' | '-' | '_' | '/' | '.')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authored_tags_keep_notes_case_and_code_rules() {
        let text = concat!(
            "<!-- jwm-tags: Work, 中文, work, Project/API, İ -->\r\n",
            "```markdown\n<!-- jwm-tags: fenced -->\n```\n",
            "~~~markdown\n<!-- jwm-tags: tilde -->\n~~~\n",
            "`quoted\n<!-- jwm-tags: inline -->\nquoted`\n",
            "<!-- jwm-tags: report, unresolved spaces -->\n",
            "<!-- jwm-tags: extra --> trailing\n",
            "    <!-- jwm-tags: indented -->\n",
            "<!-- jwm-tags: Final -->",
        );
        assert_eq!(
            tags(text).into_iter().collect::<Vec<_>>(),
            ["final", "i\u{0307}", "project/api", "work", "中文"],
        );
        assert!(valid_tag("i\u{0307}"));
        assert!(!valid_tag("unresolved spaces"));
    }

    #[test]
    fn preserves_notes_policy_for_excess_and_overlong_tags() {
        let list = (0..64)
            .map(|id| format!("tag-{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!("<!-- jwm-tags: {list} -->\n<!-- jwm-tags: excess -->\n");
        assert!(tags(&text).is_empty());
        let text = format!(
            "<!-- jwm-tags: {}, discard -->\n<!-- jwm-tags: ok -->",
            "x".repeat(65)
        );
        assert_eq!(tags(&text).into_iter().collect::<Vec<_>>(), ["ok"]);
    }
}
