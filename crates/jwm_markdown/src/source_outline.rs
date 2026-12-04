//! Navigation and styling ranges in the original UTF-8 Markdown source.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

pub const MAX_HEADINGS: usize = 256;
const MAX_CODE_BLOCKS: usize = 2048;
const MAX_HEADING_CHARS: usize = 160;

#[derive(Debug, Eq, PartialEq)]
pub struct Heading {
    pub level: u8,
    pub title: String,
    pub offset: usize,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Outline {
    pub headings: Vec<Heading>,
    pub headings_truncated: bool,
    pub code_blocks: Vec<Range<usize>>,
}

/// Extract stable source locations without rewriting or rendering Markdown.
pub fn from_markdown(source: &str) -> Outline {
    let options = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut outline = Outline::default();
    let mut heading = None;
    let mut code = None;
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) if outline.headings.len() < MAX_HEADINGS => {
                heading = Some((
                    Heading {
                        level: level as u8,
                        title: String::new(),
                        offset: range.start,
                    },
                    0,
                ));
            }
            Event::Start(Tag::Heading { .. }) => outline.headings_truncated = true,
            Event::Text(text) | Event::Code(text) => {
                if let Some((heading, count)) = heading.as_mut() {
                    for character in text.chars().take(MAX_HEADING_CHARS - *count) {
                        *count += 1;
                        heading.title.push(character);
                    }
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((heading, count)) = heading.as_mut()
                    && *count < MAX_HEADING_CHARS
                {
                    *count += 1;
                    heading.title.push(' ');
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((mut heading, _)) = heading.take() {
                    heading.title = heading
                        .title
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !heading.title.is_empty() {
                        outline.headings.push(heading);
                    }
                }
            }
            Event::Start(Tag::CodeBlock(_)) if outline.code_blocks.len() < MAX_CODE_BLOCKS => {
                code = Some(range.start);
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(start) = code.take() {
                    outline.code_blocks.push(start..range.end);
                }
            }
            _ => {}
        }
    }
    outline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_offsets_for_headings_and_code_in_the_original_markdown() {
        let text = concat!(
            "---\r\nmeta: true\r\n---\r\n\r\n",
            "# 理论 *结果* `x()` [证据](https://example.test/)\r\n\r\n",
            "```rust\r\n# inside the code block\r\n```\r\n\r\n",
            "实际检验\r\n---------\r\n\r\n",
            "    let x = 1;\r\n",
        );
        let outline = from_markdown(text);
        assert_eq!(
            outline.headings,
            [
                Heading {
                    level: 1,
                    title: "理论 结果 x() 证据".into(),
                    offset: text.find("# 理论").unwrap(),
                },
                Heading {
                    level: 2,
                    title: "实际检验".into(),
                    offset: text.find("实际检验").unwrap(),
                },
            ]
        );
        assert!(!outline.headings_truncated);
        assert_eq!(outline.code_blocks.len(), 2);
        assert!(text[outline.code_blocks[0].clone()].contains("# inside the code block"));
        assert!(text[outline.code_blocks[1].clone()].contains("let x = 1;"));
    }

    #[test]
    fn bounds_navigation_entries_and_heading_labels() {
        let first = format!("# {}\n\n", "文".repeat(MAX_HEADING_CHARS + 10));
        let source = first + &"## Repeated\n\n".repeat(MAX_HEADINGS);
        let outline = from_markdown(&source);
        assert_eq!(outline.headings.len(), MAX_HEADINGS);
        assert_eq!(outline.headings[0].title.chars().count(), MAX_HEADING_CHARS);
        assert!(outline.headings_truncated);
    }
}
