//! Explicit portable anchors attached to the immediately following AST block.
use crate::markdown::{BLOCK_PREFIX, new_id, valid_id};
use std::{collections::HashMap, ops::Range};

type ParsedBlocks = (Vec<Range<usize>>, HashMap<String, Range<usize>>);

/// Reads the ID from one complete block marker line, with or without a line ending.
pub fn marker_id(line: &str) -> Option<&str> {
    line.trim_end_matches(['\n', '\r'])
        .strip_prefix(BLOCK_PREFIX)
        .and_then(|value| value.strip_suffix(" -->"))
        .filter(|id| valid_id(id))
}

fn parsed(text: &str) -> Result<ParsedBlocks, String> {
    let blocks = jwm_markdown::block_ranges(text, 256 * 1024).ok_or("块链接解析超出范围。")?;
    let mut anchors = HashMap::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        // Markers in a parsed code/list/quote block are inert examples.
        if line.trim_start().starts_with("<!-- jwm-block-id:")
            && !blocks
                .get(blocks.partition_point(|block| block.end <= offset))
                .is_some_and(|block| block.contains(&offset))
        {
            let id = marker_id(line).ok_or("块标记格式无效，请保留完整独立注释行。")?;
            let start = offset + line.len();
            let block = blocks
                .iter()
                .find(|block| block.start == start)
                .ok_or("块标记已失去紧邻的目标，请修复或删除标记。")?;
            if anchors.insert(id.to_owned(), block.clone()).is_some() {
                return Err("发现重复块 ID，无法安全定位。".into());
            }
        }
        offset += line.len();
    }
    Ok((blocks, anchors))
}

/// Returns the UTF-8 byte range of a uniquely identified Markdown block.
pub fn resolve(text: &str, id: &str) -> Result<Range<usize>, String> {
    if !valid_id(id) {
        return Err("块链接 ID 无效。".into());
    }
    parsed(text)?
        .1
        .remove(id)
        .ok_or("块链接目标已不存在。".into())
}

/// Inserts a marker if needed, returning the source, updated cursor, and block ID.
pub fn anchor(text: &str, cursor: usize) -> Result<(String, usize, String), String> {
    let (blocks, anchors) = parsed(text)?;
    let block = blocks
        .into_iter()
        .find(|block| block.contains(&cursor) || (cursor == text.len() && block.end == cursor))
        .ok_or("请将光标放在段落、标题、列表、引用或代码块中。")?;
    if let Some((id, _)) = anchors.iter().find(|(_, range)| **range == block) {
        return Ok((text.to_owned(), cursor, id.clone()));
    }
    let id = new_id()?;
    let marker = format!("{BLOCK_PREFIX}{id} -->\n");
    let mut output = text.to_owned();
    output.insert_str(block.start, &marker);
    resolve(&output, &id)?;
    Ok((output, cursor + marker.len(), id))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn yaml_front_matter_remains_at_byte_zero_and_is_never_an_anchor_target() {
        for ending in ["---", "..."] {
            let front = format!("---\ntitle: Plan\ntags: [work, research]\n{ending}\n");
            let source = format!("{front}\nBody paragraph\n\n<!-- jwm-tags: work,research -->\n");
            assert!(anchor(&source, 1).is_err());
            assert!(anchor(&source, source.find("tags:").unwrap()).is_err());
            let (anchored, _, id) = anchor(&source, source.find("Body").unwrap()).unwrap();
            assert!(anchored.starts_with(&front));
            assert_eq!(
                crate::markdown::tags(&anchored),
                crate::markdown::tags(&source)
            );
            assert_eq!(
                anchored[resolve(&anchored, &id).unwrap()].trim(),
                "Body paragraph"
            );
        }
        assert!(anchor("---\n", 1).is_ok());
    }

    #[test]
    fn bounded_parser_ignores_examples_and_rejects_malformed_metadata() {
        assert!(anchor(&"x".repeat(256 * 1024 + 1), 0).is_err());
        assert!(anchor(&"x\n\n".repeat(8193), 0).is_err());
        let malformed = "<!-- jwm-block-id: broken -->\ntext\n";
        assert!(anchor(malformed, malformed.len() - 2).is_err());
        let example = "```markdown\n<!-- jwm-block-id: broken -->\n```\n";
        let (text, _, id) = anchor(example, 1).unwrap();
        assert!(resolve(&text, &id).is_ok());
    }

    #[test]
    fn blocks_survive_edits_and_reject_duplicate_or_orphan_markers() {
        for source in [
            "plain **text**\n",
            "# Heading\n",
            "- one\n- two\n",
            "> quote\n> next\n",
            "```rust\nlet a = 1;\n```\n",
            "    indented code\n",
            "a | b\n--|--\nc | d\n",
            "---\n",
        ] {
            let (anchored, cursor, id) = anchor(source, 1).unwrap();
            let range = resolve(&anchored, &id).unwrap();
            assert_eq!(
                anchored[range.clone()].trim_end_matches('\n'),
                source.trim_end_matches('\n')
            );
            assert_eq!(anchor(&anchored, cursor).unwrap().2, id);
            let edited = format!("new paragraph\n\n{anchored}");
            assert_eq!(
                edited[resolve(&edited, &id).unwrap()].trim_end_matches('\n'),
                source.trim_end_matches('\n')
            );
            assert!(resolve(&format!("{anchored}\n{anchored}"), &id).is_err());
            assert!(resolve(&anchored[..range.start], &id).is_err());
            assert!(resolve(&anchored.replacen(" -->\n", " -->\n\n", 1), &id).is_err());
        }
    }
}
