//! The portable Markdown metadata and stable links used by Notes and Files.

use std::{fs, io::Read};

use jwm_markdown::metadata::{TAG_PREFIX, outside_code_spans as source_spans};
pub use jwm_markdown::metadata::{tags, valid_tag};

pub use jwm_markdown::references::{excerpt_reference, valid_id};

const DOCUMENT_PREFIX: &str = "<!-- jwm-document-id: ";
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
