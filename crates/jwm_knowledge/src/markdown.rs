//! The portable Markdown metadata and stable links used by Notes and Files.

use std::{collections::HashMap, fs, io::Read};

const DOCUMENT_PREFIX: &str = "<!-- jwm-document-id: ";
const TAG_PREFIX: &str = "<!-- jwm-tags: ";
pub(crate) const BLOCK_PREFIX: &str = "<!-- jwm-block-id: ";

/// Identifies metadata lines that should be omitted from display titles.
pub fn is_metadata_line(line: &str) -> bool {
    line.ends_with(" -->")
        && [DOCUMENT_PREFIX, TAG_PREFIX, BLOCK_PREFIX]
            .iter()
            .any(|prefix| line.starts_with(prefix))
}

/// Formats a stable document or block link with a display title safe for wiki-link syntax.
pub fn link(document_id: &str, block_id: Option<&str>, title: &str) -> String {
    let title = title.replace(['|', '[', ']', '\n', '\r'], " ");
    match block_id {
        Some(block_id) => format!("[[id:{document_id}#{block_id}|{title}]]"),
        None => format!("[[id:{document_id}|{title}]]"),
    }
}

/// A durable excerpt reference with no filesystem path or database row number.
pub fn excerpt_reference(id: &str) -> Option<String> {
    valid_id(id).then(|| format!("[来源](jwm-knowledge:excerpt/{id})"))
}

fn source_spans(text: &str) -> Vec<std::ops::Range<usize>> {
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

/// Reads a standalone ID outside code examples, rejecting malformed or duplicate IDs.
pub fn document_id(text: &str) -> Result<Option<String>, String> {
    let mut found = None;
    let spans = source_spans(text);
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with(DOCUMENT_PREFIX) {
            let index = spans.partition_point(|span| span.end <= offset);
            if spans
                .get(index)
                .is_some_and(|span| span.start <= offset && span.end >= offset + line.len())
            {
                let id = line
                    .strip_prefix(DOCUMENT_PREFIX)
                    .and_then(|line| line.strip_suffix(" -->"))
                    .filter(|id| valid_id(id))
                    .ok_or("笔记的文档 ID 无效，请检查元数据。")?;
                if found.is_some() {
                    return Err("笔记包含多个文档 ID，无法确定身份。".into());
                }
                found = Some(id.to_owned());
            }
        }
        offset += raw.len();
    }
    Ok(found)
}

/// Preserves the known document identity when restoring historical Markdown.
pub fn restore_identity(text: &str, identity: &str) -> Result<String, String> {
    let spans = source_spans(text);
    let canonical = format!("{DOCUMENT_PREFIX}{identity} -->");
    let mut result = String::new();
    let mut offset = 0;
    let mut inserted = false;
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        let index = spans.partition_point(|span| span.end <= offset);
        if line.starts_with(DOCUMENT_PREFIX)
            && spans
                .get(index)
                .is_some_and(|span| span.start <= offset && span.end >= offset + line.len())
        {
            if !inserted {
                result.push_str(&canonical);
                inserted = true;
            }
            result.push_str(&raw[line.len()..]);
        } else {
            result.push_str(raw);
        }
        offset += raw.len();
    }
    if !inserted {
        let appended = with_identity(&result, identity);
        if document_id(&appended)?.as_deref() == Some(identity) {
            return Ok(appended);
        }
        let mut insertion = 0;
        if result.starts_with("---\n") || result.starts_with("---\r\n") {
            let mut offset = 0;
            for (index, line) in result.split_inclusive('\n').enumerate() {
                offset += line.len();
                if index > 0 && matches!(line.trim(), "---" | "...") {
                    insertion = offset;
                    break;
                }
            }
        }
        result.insert_str(insertion, &format!("{canonical}\n"));
    }
    if document_id(&result)?.as_deref() != Some(identity) {
        return Err("此版本无法保留当前文档 ID，当前内容已保留。".into());
    }
    Ok(result)
}

/// Checks the 32-character lowercase hexadecimal wire format used by document and block IDs.
pub fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn new_id() -> Result<String, String> {
    let mut bytes = [0; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Appends the existing document ID marker to the original source.
pub fn with_identity(text: &str, id: &str) -> String {
    format!("{text}\n{DOCUMENT_PREFIX}{id} -->\n")
}

/// The UTF-8 byte range, document ID, and optional block ID of a stable link.
pub type LinkTarget = (std::ops::Range<usize>, String, Option<String>);

pub fn links(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    link_targets(text)
        .into_iter()
        .map(|(range, id, _)| (range, id))
        .collect()
}

pub fn link_targets(text: &str) -> Vec<LinkTarget> {
    let mut result = Vec::new();
    for span in source_spans(text) {
        let source = &text[span.clone()];
        let mut start = 0;
        while let Some(offset) = source[start..].find("[[id:") {
            let begin = start + offset;
            let Some(end) = source[begin + 5..]
                .find("]]")
                .map(|offset| begin + 5 + offset)
            else {
                break;
            };
            let target = source[begin + 5..end].split('|').next().unwrap();
            let (id, block) = target
                .split_once('#')
                .map_or((target, None), |(id, block)| (id, Some(block)));
            if valid_id(id) && block.is_none_or(valid_id) {
                result.push((
                    span.start + begin..span.start + end + 2,
                    id.to_owned(),
                    block.map(str::to_owned),
                ));
            }
            start = end + 2;
        }
    }
    result
}

/// Portable tag metadata lives on standalone Markdown comment lines.
pub fn tags(text: &str) -> std::collections::BTreeSet<String> {
    let spans = source_spans(text);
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
                let values: Vec<_> = value.split(',').map(str::trim).collect();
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
    fn excerpt_reference_requires_a_durable_id() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            excerpt_reference(id).as_deref(),
            Some("[来源](jwm-knowledge:excerpt/0123456789abcdef0123456789abcdef)")
        );
        assert!(excerpt_reference(&id.to_uppercase()).is_none());
        assert!(excerpt_reference("../../../notes/private.md").is_none());
    }

    #[test]
    fn block_link_target_validation_preserves_document_grouping() {
        let id = "0123456789abcdef0123456789abcdef";
        let block = "fedcba9876543210fedcba9876543210";
        let text = format!("[[id:{id}#{block}|block]] [[id:{id}|doc]] [[id:{id}#bad|bad]]");
        assert_eq!(
            link(id, Some(block), "Doc | [a]\r\n"),
            format!("[[id:{id}#{block}|Doc    a   ]]")
        );
        let targets = link_targets(&text);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].1, id);
        assert_eq!(targets[0].2.as_deref(), Some(block));
        assert!(targets[1].2.is_none());
        assert_eq!(
            links(&text)
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>(),
            vec![id, id]
        );
    }

    #[test]
    fn code_examples_do_not_create_document_ids_or_knowledge_links() {
        let id = "0123456789abcdef0123456789abcdef";
        let link = format!("[[id:{id}|Target]]");
        let text = format!(
            "```markdown\n{link}\n<!-- jwm-document-id: bad -->\n```\n`{link}` and ``code {link}``\n~~~\n{link}\n~~~\n{link}\n"
        );
        assert_eq!(links(&text).len(), 1);
        assert!(document_id(&text).unwrap().is_none());
        assert_eq!(links(&format!("unmatched ` text {link}")).len(), 1);
        assert_eq!(
            links(&format!("`multiline\n{link}\ncode`\n{link}")).len(),
            1
        );
    }

    #[test]
    fn identity_metadata_and_link_ranges_reject_ambiguous_or_malformed_ids() {
        let id = "0123456789abcdef0123456789abcdef";
        let text = with_identity("\u{feff}Original\r\n[[example]]", id);
        assert!(text.starts_with("\u{feff}Original\r\n[[example]]"));
        assert_eq!(document_id(&text).unwrap().as_deref(), Some(id));
        assert!(document_id(&with_identity(&text, id)).is_err());
        assert!(document_id("<!-- jwm-document-id: bad -->").is_err());
        let link = format!("中 [[id:{id}|文档]] 后");
        let parsed = links(&link);
        assert_eq!(parsed.len(), 1);
        assert_eq!(&link[parsed[0].0.clone()], format!("[[id:{id}|文档]]"));
        assert!(links("[[id:bad|invalid]]").is_empty());
    }
}
