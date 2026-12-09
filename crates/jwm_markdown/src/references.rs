//! Stable research references in authored Markdown.

use std::ops::Range;

use pulldown_cmark::{CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};

const EXCERPT_DESTINATION: &str = "jwm-knowledge:excerpt/";
const NOTE_SYNTAX: &str = "[[id:";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Excerpt,
    Note,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Link<'a> {
    pub kind: Kind,
    pub id: &'a str,
    pub block_id: Option<&'a str>,
    /// UTF-8 byte range of the complete reference in the original document.
    pub range: Range<usize>,
}

/// Checks the 32-character lowercase hexadecimal wire format of stable IDs.
pub fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Extracts a stable excerpt ID from its canonical URI.
pub fn excerpt_id(uri: &str) -> Option<&str> {
    uri.strip_prefix(EXCERPT_DESTINATION)
        .filter(|id| valid_id(id))
}

/// Formats the canonical URI of a saved excerpt.
pub fn excerpt_uri(id: &str) -> Option<String> {
    valid_id(id).then(|| format!("{EXCERPT_DESTINATION}{id}"))
}

/// A durable excerpt reference with no filesystem path or database row number.
pub fn excerpt_reference(id: &str) -> Option<String> {
    excerpt_uri(id).map(|uri| format!("[来源]({uri})"))
}

/// Read live inline excerpt citations and Notes wiki links in source order.
/// Quoted examples, code, images, HTML, and front matter do not author references.
pub fn links(source: &str) -> Vec<Link<'_>> {
    let has_wiki = source.contains(NOTE_SYNTAX);
    if !has_wiki && !source.contains(EXCERPT_DESTINATION) {
        return Vec::new();
    }
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    // The wikilink extension can claim delimiters inside a CommonMark image's
    // alt text, so preserve image ranges from the parse without wikilinks.
    let image_events = (has_wiki && source.contains("!["))
        .then(|| Parser::new_ext(source, options).into_offset_iter());
    let mut images = image_events
        .into_iter()
        .flatten()
        .filter_map(|(event, range)| {
            matches!(event, Event::Start(Tag::Image { .. })).then_some(range)
        })
        .peekable();
    let mut result = Vec::new();
    let mut excluded = 0;
    let mut inline_html = Vec::new();
    for (event, range) in
        Parser::new_ext(source, options | Options::ENABLE_WIKILINKS).into_offset_iter()
    {
        match event {
            Event::Start(Tag::BlockQuote(_) | Tag::Image { .. }) => excluded += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::Image) => excluded -= 1,
            Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::TableCell | TagEnd::Item,
            ) => {
                inline_html.clear();
            }
            Event::InlineHtml(_) if excluded == 0 => {
                update_inline_html(&mut inline_html, &source[range]);
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url: CowStr::Borrowed(destination),
                ..
            }) if excluded == 0 && inline_html.is_empty() => {
                while images.peek().is_some_and(|image| image.end <= range.start) {
                    images.next();
                }
                if images
                    .peek()
                    .is_some_and(|image| image.start <= range.start)
                {
                    continue;
                }
                if let Some(link) = reference(link_type, destination, source, range) {
                    result.push(link);
                }
            }
            _ => (),
        }
    }
    result
}

fn reference<'a>(
    link_type: LinkType,
    destination: &'a str,
    source: &'a str,
    range: Range<usize>,
) -> Option<Link<'a>> {
    let (id, block_id) = match link_type {
        LinkType::Inline => {
            return Some(Link {
                kind: Kind::Excerpt,
                id: excerpt_id(destination)?,
                block_id: None,
                range,
            });
        }
        LinkType::WikiLink { .. } => {
            let syntax = source[range.clone()]
                .strip_prefix(NOTE_SYNTAX)?
                .strip_suffix("]]")?;
            let target = syntax.split_once('|').map_or(syntax, |(target, _)| target);
            target
                .split_once('#')
                .map_or((target, None), |(id, block_id)| (id, Some(block_id)))
        }
        _ => return None,
    };
    (valid_id(id) && block_id.is_none_or(valid_id)).then_some(Link {
        kind: Kind::Note,
        id,
        block_id,
        range,
    })
}

fn update_inline_html<'a>(open_tags: &mut Vec<&'a str>, syntax: &'a str) {
    let syntax = syntax.strip_prefix('<').unwrap_or_default();
    let closing = syntax.starts_with('/');
    let name = syntax
        .strip_prefix('/')
        .unwrap_or(syntax)
        .split(|ch: char| ch.is_ascii_whitespace() || ch == '/' || ch == '>')
        .next()
        .unwrap_or_default();
    if !name.starts_with(|ch: char| ch.is_ascii_alphabetic()) {
        return;
    }
    if closing {
        if open_tags
            .last()
            .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
        {
            open_tags.pop();
        }
    } else if !syntax.ends_with("/>")
        && ![
            "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
            "source", "track", "wbr",
        ]
        .iter()
        .any(|tag| tag.eq_ignore_ascii_case(name))
    {
        open_tags.push(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const BLOCK: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn reads_source_order_and_exact_utf8_ranges() {
        let excerpt = excerpt_reference(ID).unwrap();
        let wiki = format!("[[id:{ID}#{BLOCK}|注釈 😀]]");
        let bare = format!("[[id:{ID}]]");
        let source = format!("# 中文 😀 {wiki}\n\n> 引用样例 {excerpt}\n\n{excerpt} 与 {bare}");
        let found = links(&source);
        assert_eq!(found.len(), 3);
        for (link, kind, syntax, block_id) in [
            (&found[0], Kind::Note, wiki.as_str(), Some(BLOCK)),
            (&found[1], Kind::Excerpt, excerpt.as_str(), None),
            (&found[2], Kind::Note, bare.as_str(), None),
        ] {
            assert_eq!(link.kind, kind);
            assert_eq!(link.id, ID);
            assert_eq!(link.block_id, block_id);
            assert_eq!(&source[link.range.clone()], syntax);
        }
    }

    #[test]
    fn skips_code_quotes_html_images_and_escapes() {
        let excerpt = excerpt_reference(ID).unwrap();
        let wiki = format!("[[id:{ID}|Title]]");
        for source in [
            format!("~~~md\n{excerpt}\n{wiki}\n~~~"),
            format!("    {excerpt}\n    {wiki}"),
            format!("Example ``{excerpt} {wiki}``."),
            format!("> quoted {excerpt}\ncontinued {wiki}"),
            format!("- > Nested quote {excerpt} {wiki}"),
            format!("<!-- {excerpt}\n{wiki} -->"),
            format!("<pre>\n{excerpt}\n{wiki}\n</pre>"),
            format!("Example <span title=\"example\"><code>{excerpt} {wiki}</code></span>."),
            format!("!{excerpt} !{wiki}"),
            format!("![image alt {excerpt} {wiki}](image.png)"),
            format!("\\{excerpt} \\{wiki}"),
            format!("\\[\\[id:{ID}|Title]]"),
            format!("[source](jwm-knowledge\\:excerpt/{ID})"),
            format!("---\nexcerpt: {excerpt}\nnote: {wiki}\n---\n\nBody"),
        ] {
            assert!(links(&source).is_empty(), "{source:?}");
        }
    }

    #[test]
    fn limits_destinations_to_canonical_inline_links() {
        let upper = ID.to_ascii_uppercase();
        let excerpt = excerpt_reference(ID).unwrap();
        let acceptable = format!("[another label](<jwm-knowledge:excerpt/{ID}> \"title\")");
        let source = format!(
            "见 <b>HTML</B> <br> {acceptable} {excerpt}\n\n\
             [bad](jwm-knowledge:excerpt/{ID}#page=1) [bad](jwm-knowledge:excerpt/{upper})\n\
             [[id:{ID}#invalid|bad]] [[id:{upper}|bad]] <jwm-knowledge:excerpt/{ID}>\n\
             [reference link][ref]\n\n[ref]: jwm-knowledge:excerpt/{ID}"
        );
        let found = links(&source);
        assert_eq!(found.len(), 2);
        assert_eq!(&source[found[0].range.clone()], acceptable);
        assert_eq!(&source[found[1].range.clone()], excerpt);
        assert!(excerpt_reference(&upper).is_none());
        let uri = excerpt_uri(ID).unwrap();
        assert_eq!(excerpt_id(&uri), Some(ID));
        assert!(excerpt_id(&format!("{uri}/elsewhere")).is_none());
        assert!(excerpt_id(&uri.replace("jwm-knowledge:", "JWM-knowledge:")).is_none());
    }
}

/// Proposed in-memory edit for a completed capture, not permission to save.
/// A caller must still verify the pinned destination and editor revision.
#[derive(Debug, Eq, PartialEq)]
pub enum ExcerptDraftEdit {
    AlreadyPresent,
    Insert { at: usize, text: String },
}

#[derive(Debug, Eq, PartialEq)]
pub enum ExcerptDraftError {
    InvalidId,
    InvalidCursor,
    ActiveSelection,
    WouldChangeReferences,
}

/// Plan an insertion without deleting selected text or treating an example
/// in a code block as a saved citation. The returned byte offset is usable
/// only against the exact draft snapshot that was inspected.
pub fn plan_excerpt_draft_edit(
    draft: &str,
    cursor: usize,
    anchor: usize,
    id: &str,
) -> Result<ExcerptDraftEdit, ExcerptDraftError> {
    let reference = excerpt_reference(id).ok_or(ExcerptDraftError::InvalidId)?;
    if !draft.is_char_boundary(cursor) {
        return Err(ExcerptDraftError::InvalidCursor);
    }
    let matches = |link: &Link<'_>| link.kind == Kind::Excerpt && link.id == id;
    let previous = links(draft);
    if previous.iter().any(matches) {
        return Ok(ExcerptDraftEdit::AlreadyPresent);
    }
    if cursor != anchor {
        return Err(ExcerptDraftError::ActiveSelection);
    }
    if previous
        .iter()
        .any(|link| link.range.start < cursor && cursor < link.range.end)
    {
        return Err(ExcerptDraftError::WouldChangeReferences);
    }
    let mut proposed = String::with_capacity(draft.len().saturating_add(reference.len()));
    proposed.push_str(&draft[..cursor]);
    proposed.push_str(&reference);
    proposed.push_str(&draft[cursor..]);
    let expected = cursor..cursor + reference.len();
    let updated = links(&proposed);
    let mut inherited = updated.iter().filter(|link| link.range != expected);
    let preserved = previous.len() + 1 == updated.len()
        && previous.iter().all(|old| {
            let by = if old.range.start >= cursor {
                reference.len()
            } else {
                0
            };
            inherited.next().is_some_and(|new| {
                new.kind == old.kind
                    && new.id == old.id
                    && new.block_id == old.block_id
                    && new.range == (old.range.start + by..old.range.end + by)
            })
        });
    if !preserved
        || !updated
            .iter()
            .any(|link| matches(link) && link.range == expected)
    {
        return Err(ExcerptDraftError::WouldChangeReferences);
    }
    Ok(ExcerptDraftEdit::Insert {
        at: cursor,
        text: reference,
    })
}

#[cfg(test)]
mod draft_edit_tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn unicode_cursor_inserts_without_changing_surrounding_bytes() {
        let draft = "先看： 结论";
        let at = "先看： ".len();
        let ExcerptDraftEdit::Insert { at: actual, text } =
            plan_excerpt_draft_edit(draft, at, at, ID).unwrap()
        else {
            panic!("missing edit");
        };
        assert_eq!(actual, at);
        let saved = format!("{}{}{}", &draft[..at], text, &draft[at..]);
        assert_eq!(links(&saved)[0].range, at..at + text.len());
        assert_eq!(
            plan_excerpt_draft_edit(&saved, saved.len(), saved.len(), ID),
            Ok(ExcerptDraftEdit::AlreadyPresent)
        );
        assert_eq!(
            plan_excerpt_draft_edit(draft, 1, 1, ID),
            Err(ExcerptDraftError::InvalidCursor)
        );
    }

    #[test]
    fn inert_examples_are_not_duplicate_and_inert_insertions_fail() {
        let example = excerpt_reference(ID).unwrap();
        let draft = format!("\x60\x60\x60md\n{example}\n\x60\x60\x60\n\n正文 ");
        assert!(matches!(
            plan_excerpt_draft_edit(&draft, draft.len(), draft.len(), ID),
            Ok(ExcerptDraftEdit::Insert { .. })
        ));
        assert_eq!(
            plan_excerpt_draft_edit(&draft, 6, 6, ID),
            Err(ExcerptDraftError::WouldChangeReferences)
        );
        assert_eq!(
            plan_excerpt_draft_edit("> quote ", 8, 8, ID),
            Err(ExcerptDraftError::WouldChangeReferences)
        );
    }

    #[test]
    fn leaves_selection_and_existing_links_unchanged() {
        const OTHER: &str = "fedcba9876543210fedcba9876543210";
        let draft = excerpt_reference(OTHER).unwrap();
        assert_eq!(
            plan_excerpt_draft_edit(&draft, draft.len(), 0, ID),
            Err(ExcerptDraftError::ActiveSelection)
        );
        assert_eq!(
            plan_excerpt_draft_edit(&draft, 1, 1, ID),
            Err(ExcerptDraftError::WouldChangeReferences)
        );
        assert!(matches!(
            plan_excerpt_draft_edit(&draft, 0, 0, ID),
            Ok(ExcerptDraftEdit::Insert { .. })
        ));
    }

    #[test]
    fn refuses_noncanonical_request_id() {
        assert_eq!(
            plan_excerpt_draft_edit("", 0, 0, "../another"),
            Err(ExcerptDraftError::InvalidId)
        );
    }
}
