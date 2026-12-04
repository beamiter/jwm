//! Bounded CommonMark to Pango markup; no URL use or external resources.

mod highlight;
mod math;
pub mod metadata;
pub mod references;
pub mod source_outline;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

const MAX_MARKUP_BYTES: usize = 2 * 1024 * 1024;

fn push_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            ch if ch <= '\u{1f}' && !matches!(ch, '\t' | '\r' | '\n') => out.push('�'),
            ch => out.push(ch),
        }
    }
}

/// Translate a bounded CommonMark preview to inert Pango markup.
pub fn pango_markup(source: &str, max_source_bytes: usize) -> Option<String> {
    render(source, max_source_bytes, None, false)
}

/// Render normally, except complete top-level HTML-block events accepted by
/// `hide` are omitted. Inline HTML, nested HTML and code events are unaffected.
pub fn pango_markup_filter_block_html(
    source: &str,
    max_source_bytes: usize,
    hide: impl Fn(&str) -> bool,
) -> Option<String> {
    render(source, max_source_bytes, Some(&hide), false)
}

/// Notes' inert advanced preview: bounded math subset and lexical fenced-code
/// accents. Generic renderers retain their original plain behavior.
pub fn advanced_pango_markup(
    source: &str,
    max_source_bytes: usize,
    hide: impl Fn(&str) -> bool,
) -> Option<String> {
    render(source, max_source_bytes, Some(&hide), true)
}

fn render(
    source: &str,
    max_source_bytes: usize,
    hide: Option<&dyn Fn(&str) -> bool>,
    advanced: bool,
) -> Option<String> {
    if source.len() > max_source_bytes {
        return None;
    }
    let mut output = String::new();
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    if advanced {
        options |= Options::ENABLE_MATH;
    }
    let mut code = None::<(String, String)>;
    let mut depth = 0usize;
    let mut top_html = false;
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match &event {
            Event::Start(tag) => {
                if depth == 0 {
                    top_html = matches!(tag, Tag::HtmlBlock);
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    top_html = false;
                }
            }
            Event::Html(_) if top_html && depth == 1 => {
                // Predicates see complete original physical lines. The parser can
                // split indentation/trailing text into separate HTML events.
                let start = source[..range.start]
                    .rfind('\n')
                    .map_or(0, |index| index + 1);
                let end = if source[..range.end].ends_with('\n') {
                    range.end
                } else {
                    source[range.end..]
                        .find('\n')
                        .map_or(source.len(), |index| range.end + index + 1)
                };
                if hide.is_some_and(|hide| hide(&source[start..end])) {
                    continue;
                }
            }
            _ => (),
        }
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    let size = match level {
                        pulldown_cmark::HeadingLevel::H1 => "xx-large",
                        pulldown_cmark::HeadingLevel::H2 => "x-large",
                        _ => "large",
                    };
                    output.push_str(&format!("<span weight=\"bold\" size=\"{size}\">"));
                }
                Tag::Strong => output.push_str("<b>"),
                Tag::Emphasis => output.push_str("<i>"),
                Tag::Strikethrough => output.push_str("<s>"),
                Tag::CodeBlock(kind) => {
                    output.push_str("<tt>");
                    if advanced
                        && let pulldown_cmark::CodeBlockKind::Fenced(info) = kind
                        && highlight::supported(&info)
                    {
                        code = Some((info.into_string(), String::new()));
                    }
                }
                Tag::Link { .. } => output.push_str("<u>"),
                Tag::Image { .. } => output.push_str("[图片："),
                Tag::List(start) => lists.push(start),
                Tag::Item => {
                    output.push_str(&"  ".repeat(lists.len().saturating_sub(1).min(32)));
                    if let Some(Some(number)) = lists.last_mut() {
                        output.push_str(&format!("{number}. "));
                        *number = number.saturating_add(1);
                    } else {
                        output.push_str("• ");
                    }
                }
                Tag::BlockQuote(_) => output.push_str("│ "),
                _ => (),
            },
            Event::End(tag) => match tag {
                TagEnd::Heading(_) => output.push_str("</span>\n\n"),
                TagEnd::Strong => output.push_str("</b>"),
                TagEnd::Emphasis => output.push_str("</i>"),
                TagEnd::Strikethrough => output.push_str("</s>"),
                TagEnd::CodeBlock => {
                    if let Some((info, text)) = code.take() {
                        output.push_str(&highlight::render(&text, &info));
                    }
                    output.push_str("</tt>\n");
                }
                TagEnd::Link => output.push_str("</u>"),
                TagEnd::Image => output.push(']'),
                TagEnd::List(_) => {
                    lists.pop();
                }
                TagEnd::Paragraph | TagEnd::BlockQuote(_) | TagEnd::Table => {
                    output.push_str("\n\n")
                }
                TagEnd::Item | TagEnd::TableRow | TagEnd::TableHead => output.push('\n'),
                TagEnd::TableCell => output.push_str("  │  "),
                _ => (),
            },
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => {
                if let Some((_, buffered)) = &mut code {
                    buffered.push_str(&text);
                } else {
                    push_escaped(&mut output, &text);
                }
            }
            ref math_event @ (Event::InlineMath(ref text) | Event::DisplayMath(ref text)) => {
                let display = matches!(math_event, Event::DisplayMath(_));
                if display {
                    output.push('\n');
                }
                if let Some(formula) = math::render(text, display) {
                    output.push_str(&formula);
                } else {
                    push_escaped(&mut output, &source[range]);
                }
                if display {
                    output.push_str("\n\n");
                }
            }
            Event::Code(text) => {
                output.push_str("<tt>");
                push_escaped(&mut output, &text);
                output.push_str("</tt>");
            }
            Event::SoftBreak => output.push(' '),
            Event::HardBreak => output.push('\n'),
            Event::Rule => output.push_str("\n────────────────\n"),
            Event::TaskListMarker(done) => output.push_str(if done { "☑ " } else { "☐ " }),
            _ => (),
        }
        if output.len() > MAX_MARKUP_BYTES {
            return None;
        }
    }
    Some(output)
}

/// Source ranges of top-level CommonMark blocks suitable for a preceding inert
/// anchor comment. Nested list/quote content belongs to its outer block. HTML
/// blocks and initial YAML metadata are deliberately excluded. Parsing and output count are bounded.
pub fn block_ranges(source: &str, max_source_bytes: usize) -> Option<Vec<std::ops::Range<usize>>> {
    if source.len() > max_source_bytes {
        return None;
    }
    let mut depth = 0usize;
    let mut blocks = Vec::new();
    let options = Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    for (event, mut range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0
                    && matches!(
                        tag,
                        Tag::Paragraph
                            | Tag::Heading { .. }
                            | Tag::CodeBlock(_)
                            | Tag::BlockQuote(_)
                            | Tag::List(_)
                            | Tag::Table(_)
                    )
                {
                    // Expand only outer block starts, never scan inline events.
                    // Indented blocks' parser ranges can begin after their indentation.
                    // The anchor must precede the complete source line.
                    let line_start = source[..range.start]
                        .rfind('\n')
                        .map_or(0, |index| index + 1);
                    if source[line_start..range.start]
                        .bytes()
                        .all(|byte| matches!(byte, b' ' | b'\t'))
                    {
                        range.start = line_start;
                    }
                    if blocks.len() == 8192 {
                        return None;
                    }
                    blocks.push(range);
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            Event::Rule if depth == 0 => {
                if blocks.len() == 8192 {
                    return None;
                }
                blocks.push(range);
            }
            _ => (),
        }
    }
    Some(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advanced_math_is_inert_bounded_and_plain_rendering_is_unchanged() {
        let source = r"Inline $E=mc^2$ and $x_{i}+\alpha$.";
        let rich = advanced_pango_markup(source, 1024, |_| false).unwrap();
        assert!(rich.contains("rise=\"6000\""));
        assert!(rich.contains("rise=\"-3000\""));
        assert!(rich.contains('α'));
        let nested = advanced_pango_markup(r"$\frac{b^2}{2a}$", 1024, |_| false).unwrap();
        assert!(
            nested.contains("rise=\"12000\""),
            "nested script must rise above its numerator baseline"
        );
        let plain = pango_markup(source, 1024).unwrap();
        assert!(plain.contains(r"$E=mc^2$"));
        assert!(plain.contains(r"\alpha"));
        for source in [
            r"$\unknown{x}$",
            r"$\frac{x}$",
            r"$x^{broken$",
            r"$\input{/etc/passwd}$",
        ] {
            let rendered = advanced_pango_markup(source, 4096, |_| false).unwrap();
            assert!(rendered.contains(source), "{rendered}");
        }
        let oversized = format!("${}$", "x".repeat(4097));
        assert!(
            advanced_pango_markup(&oversized, 8192, |_| false)
                .unwrap()
                .contains(&oversized)
        );
        assert!(advanced_pango_markup(source, source.len() - 1, |_| false).is_none());
    }

    #[test]
    fn lexical_code_accents_are_explicit_language_only_and_preserve_source_text() {
        for (language, code) in [
            ("rust", "let n = 42; // note\n"),
            ("python", "def f():\n    return 'ok' # note\n"),
            ("javascript", "const x = 42; // note\n"),
            ("json", "{\"x\": true, \"n\": 42}\n"),
            ("sql", "SELECT 42 FROM t -- note\n"),
            ("bash", "if true; then echo 'ok'; fi # note\n"),
        ] {
            let source = format!("```{language}\n{code}```\n");
            let advanced = advanced_pango_markup(&source, 4096, |_| false).unwrap();
            assert!(advanced.contains("foreground="), "{language}");
            assert!(!pango_markup(&source, 4096).unwrap().contains("foreground="));
        }
        for language in ["", "unrecognized", "mermaid"] {
            let source = format!("```{language}\n<script>let x = 42;</script>\n```\n");
            assert_eq!(
                advanced_pango_markup(&source, 4096, |_| false),
                pango_markup(&source, 4096)
            );
        }
        let code = "```rust\nfn f<'a>(s: &'a str) { let x = \"<script>&\"; }\n```";
        let actual = advanced_pango_markup(code, 4096, |_| false).unwrap();
        assert!(actual.contains("&lt;script&gt;&amp;"));
        assert!(actual.contains("weight=\"bold\">let</span>"));
    }

    #[test]
    fn pango_preview_remains_inert_and_bounded() {
        let src = "# Title\n\n**bold** [label](https://invalid.example) ![alt](file:///hidden)\n\n<script>bad</script>";
        let actual = pango_markup(src, 1024).unwrap();
        assert!(actual.contains("<b>bold</b>"));
        assert!(actual.contains("[图片：alt]"));
        assert!(actual.contains("&lt;script&gt;"));
        assert!(!actual.contains("https://"));
        assert!(!actual.contains("file:///"));
        assert!(pango_markup(src, src.len() - 1).is_none());
    }
}
