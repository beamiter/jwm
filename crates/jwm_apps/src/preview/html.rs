//! Bounded HTML-to-Pango presentation for the native Notes preview.
//!
//! Only the formatting emitted here reaches Pango. Attributes, URLs, CSS and
//! embedded programs are never interpreted or used to load resources.

const MAX_DEPTH: usize = 128;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

pub(super) fn markup(source: &str) -> String {
    if source.len() > super::MAX_PREVIEW_BYTES {
        return "预览限于 256 KiB；源文件仍可编辑和保存。".into();
    }
    let mut renderer = Renderer::default();
    let mut cursor = 0;
    while cursor < source.len() {
        if renderer.output.len() >= MAX_OUTPUT_BYTES {
            renderer.truncated = true;
            break;
        }
        let remaining = &source[cursor..];
        if remaining.starts_with("<!--") {
            cursor += remaining.find("-->").map_or(remaining.len(), |end| end + 3);
            continue;
        }
        if remaining.starts_with('<') {
            let Some(end) = tag_end(remaining) else {
                renderer.text(remaining, true);
                break;
            };
            let token = &remaining[1..end];
            if let Some(tag) = Tag::parse(token) {
                cursor += end + 1;
                if tag.closing {
                    renderer.close(&tag.name);
                } else if raw_element(&tag.name) {
                    // Raw-text content is skipped in one forward pass. Even an
                    // incomplete script or style element cannot reveal its body.
                    cursor += raw_end(&source[cursor..], &tag.name);
                } else {
                    if renderer.stack.len() >= MAX_DEPTH {
                        renderer.line_break(2);
                        renderer.text("HTML 嵌套层级超过预览上限。", false);
                        break;
                    }
                    renderer.open(tag);
                }
                continue;
            }
            if token.starts_with('!') || token.starts_with('?') {
                cursor += end + 1;
                continue;
            }
            // Consume the scanned token even when malformed. Retrying every
            // nested `<` would repeatedly scan the same suffix.
            renderer.text(&remaining[..end + 1], true);
            cursor += end + 1;
            continue;
        }
        let length = remaining.find('<').unwrap_or(remaining.len());
        renderer.text(&remaining[..length], true);
        cursor += length;
    }
    while !renderer.stack.is_empty() {
        renderer.pop();
    }
    if renderer.truncated {
        renderer.output.push_str("\n\n预览内容已达到显示上限。");
    }
    renderer.output
}

// Returns the position of `>` while respecting quoted attributes.
fn tag_end(source: &str) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in source.bytes().enumerate().skip(1) {
        match (quote, byte) {
            (Some(current), byte) if current == byte => quote = None,
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b'>') => return Some(index),
            _ => {}
        }
    }
    None
}

fn raw_element(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "head"
            | "template"
            | "iframe"
            | "object"
            | "svg"
            | "math"
            | "noscript"
    )
}

fn raw_end(source: &str, name: &str) -> usize {
    let bytes = source.as_bytes();
    for index in 0..bytes.len().saturating_sub(name.len() + 2) {
        if bytes[index] == b'<' && bytes.get(index + 1) == Some(&b'/') {
            let start = index + 2;
            let end = start + name.len();
            if bytes[start..end].eq_ignore_ascii_case(name.as_bytes())
                && bytes
                    .get(end)
                    .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'>')
            {
                return source[end..]
                    .find('>')
                    .map_or(source.len(), |close| end + close + 1);
            }
        }
    }
    source.len()
}

struct Tag<'a> {
    name: String,
    attributes: &'a str,
    closing: bool,
    self_closing: bool,
}

impl<'a> Tag<'a> {
    fn parse(source: &'a str) -> Option<Self> {
        let closing = source.starts_with('/');
        let source = if closing { &source[1..] } else { source };
        if !source.as_bytes().first()?.is_ascii_alphabetic() {
            return None;
        }
        let end = source
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'_'))
            .count();
        if source
            .as_bytes()
            .get(end)
            .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'/')
        {
            return None;
        }
        Some(Self {
            name: source[..end].to_ascii_lowercase(),
            attributes: &source[end..],
            closing,
            self_closing: source.trim_end().ends_with('/'),
        })
    }

    fn attribute(&self, wanted: &str) -> Option<&'a str> {
        let mut rest = self.attributes;
        while !rest.is_empty() {
            rest = rest.trim_start_matches(|ch: char| ch.is_ascii_whitespace() || ch == '/');
            let end = rest
                .find(|ch: char| ch.is_ascii_whitespace() || ch == '=' || ch == '/')
                .unwrap_or(rest.len());
            if end == 0 {
                break;
            }
            let name = &rest[..end];
            rest = rest[end..].trim_start_matches(|ch: char| ch.is_ascii_whitespace());
            let mut value = "";
            if let Some(after) = rest.strip_prefix('=') {
                rest = after.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
                if let Some(quote @ ('\'' | '"')) = rest.chars().next() {
                    rest = &rest[1..];
                    let end = rest.find(quote).unwrap_or(rest.len());
                    value = &rest[..end];
                    rest = &rest[(end + usize::from(end < rest.len()))..];
                } else {
                    let end = rest
                        .find(|ch: char| ch.is_ascii_whitespace())
                        .unwrap_or(rest.len());
                    value = &rest[..end];
                    rest = &rest[end..];
                }
            }
            if name.eq_ignore_ascii_case(wanted) {
                return Some(value);
            }
        }
        None
    }
}

struct Element {
    name: String,
    close: &'static str,
    block: bool,
    hidden: bool,
    pre: bool,
    list_number: Option<u64>,
}

#[derive(Default)]
struct Renderer {
    output: String,
    stack: Vec<Element>,
    trailing_breaks: usize,
    has_text: bool,
    pending_space: bool,
    last_space: bool,
    hidden: usize,
    pre: usize,
    cells: usize,
    truncated: bool,
}

impl Renderer {
    fn line_break(&mut self, count: usize) {
        self.pending_space = false;
        if self.has_text {
            for _ in self.trailing_breaks..count {
                self.output.push('\n');
            }
            self.trailing_breaks = self.trailing_breaks.max(count);
            self.last_space = true;
        }
    }

    fn character(&mut self, ch: char) {
        if self.output.len() >= MAX_OUTPUT_BYTES {
            self.truncated = true;
            return;
        }
        if self.pre == 0 && ch.is_ascii_whitespace() {
            self.pending_space = true;
            return;
        }
        if self.pending_space && self.has_text && !self.last_space {
            self.output.push(' ');
        }
        self.pending_space = false;
        match ch {
            '&' => self.output.push_str("&amp;"),
            '<' => self.output.push_str("&lt;"),
            '>' => self.output.push_str("&gt;"),
            '"' => self.output.push_str("&quot;"),
            '\'' => self.output.push_str("&apos;"),
            ch if (ch.is_control() && !matches!(ch, '\n' | '\t' | '\r'))
                || matches!(ch, '\u{fffe}' | '\u{ffff}') =>
            {
                self.output.push('�')
            }
            ch => self.output.push(ch),
        }
        self.has_text = true;
        self.trailing_breaks = if ch == '\n' {
            self.trailing_breaks + 1
        } else {
            0
        };
        self.last_space = ch.is_whitespace();
    }

    fn text(&mut self, source: &str, entities: bool) {
        if self.hidden > 0 {
            return;
        }
        let mut cursor = 0;
        while cursor < source.len() {
            let rest = &source[cursor..];
            if entities && rest.starts_with('&') {
                // Entity names are bounded, so malformed ampersands cannot
                // cause repeated scans of the complete remaining document.
                let end = rest.bytes().take(34).position(|byte| byte == b';');
                if let Some(end) = end
                    && let Some(ch) = entity(&rest[1..end])
                {
                    self.character(ch);
                    cursor += end + 1;
                    continue;
                }
            }
            let ch = rest.chars().next().unwrap();
            self.character(ch);
            cursor += ch.len_utf8();
        }
    }

    fn open(&mut self, tag: Tag<'_>) {
        let block = matches!(
            tag.name.as_str(),
            "p" | "div"
                | "section"
                | "article"
                | "main"
                | "header"
                | "footer"
                | "aside"
                | "nav"
                | "h1"
                | "h2"
                | "h3"
                | "h4"
                | "h5"
                | "h6"
                | "blockquote"
                | "pre"
                | "ul"
                | "ol"
                | "li"
                | "table"
                | "tr"
                | "dl"
                | "dt"
                | "dd"
                | "figure"
                | "figcaption"
                | "details"
                | "summary"
        );
        // HTML commonly omits these closing tags. Recover their native block
        // boundaries without letting a long list accumulate nested elements.
        match tag.name.as_str() {
            "li" => self.close_implicit(&["li"], &["ul", "ol"]),
            "tr" => self.close_implicit(&["tr"], &["table"]),
            "td" | "th" => self.close_implicit(&["td", "th"], &["tr", "table"]),
            _ => {}
        }
        if block {
            self.close_implicit(&["p"], &["div", "li", "td", "th", "body"]);
        }
        let hidden = tag.attribute("hidden").is_some();
        if hidden {
            self.hidden += 1;
        }
        let visible = self.hidden == 0;
        if visible && block {
            self.line_break(if matches!(tag.name.as_str(), "li" | "tr" | "dt" | "dd") {
                1
            } else {
                2
            });
        }
        let (open, close) = match tag.name.as_str() {
            "h1" => ("<span size=\"xx-large\" weight=\"bold\">", "</span>"),
            "h2" => ("<span size=\"x-large\" weight=\"bold\">", "</span>"),
            "h3" => ("<span size=\"large\" weight=\"bold\">", "</span>"),
            "h4" | "h5" | "h6" | "b" | "strong" | "th" | "dt" | "summary" => ("<b>", "</b>"),
            "i" | "em" | "cite" | "var" | "blockquote" => ("<i>", "</i>"),
            "u" | "ins" | "a" => ("<u>", "</u>"),
            "s" | "del" | "strike" => ("<s>", "</s>"),
            "code" | "kbd" | "samp" | "pre" => ("<tt>", "</tt>"),
            "small" => ("<small>", "</small>"),
            "sub" => ("<sub>", "</sub>"),
            "sup" => ("<sup>", "</sup>"),
            _ => ("", ""),
        };
        if visible {
            // Whitespace before an inline style belongs to the preceding run.
            if !open.is_empty() && self.pending_space && self.has_text && !self.last_space {
                self.output.push(' ');
                self.pending_space = false;
                self.last_space = true;
            }
            self.output.push_str(open);
            match tag.name.as_str() {
                "br" => {
                    // Consecutive explicit breaks carry intentional blank lines.
                    self.output.push('\n');
                    self.trailing_breaks += 1;
                    self.pending_space = false;
                    self.last_space = true;
                }
                "hr" => {
                    self.line_break(2);
                    self.text("────────────", false);
                    self.line_break(2);
                }
                "li" => {
                    let list = self
                        .stack
                        .iter_mut()
                        .rev()
                        .find(|element| matches!(element.name.as_str(), "ul" | "ol"));
                    let prefix = if let Some(Element {
                        list_number: Some(number),
                        ..
                    }) = list
                    {
                        let prefix = format!("{number}. ");
                        *number = number.saturating_add(1);
                        prefix
                    } else {
                        "• ".into()
                    };
                    self.text(&prefix, false);
                }
                "tr" => self.cells = 0,
                "td" | "th" => {
                    if self.cells > 0 {
                        self.text(" │ ", false);
                    }
                    self.cells += 1;
                }
                "img" => {
                    self.text("[图片", false);
                    if let Some(alt) = tag.attribute("alt").filter(|alt| !alt.is_empty()) {
                        self.text(" · ", false);
                        self.text(alt, true);
                    }
                    self.text("]", false);
                }
                _ => {}
            }
        }
        let void = matches!(
            tag.name.as_str(),
            "area"
                | "base"
                | "br"
                | "col"
                | "embed"
                | "hr"
                | "img"
                | "input"
                | "link"
                | "meta"
                | "param"
                | "source"
                | "track"
                | "wbr"
        );
        let pre = tag.name == "pre";
        let number = if tag.name == "ol" {
            Some(
                tag.attribute("start")
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1),
            )
        } else {
            None
        };
        self.stack.push(Element {
            name: tag.name,
            close: if visible { close } else { "" },
            block,
            hidden,
            pre,
            list_number: number,
        });
        if pre {
            self.pre += 1;
        }
        if void || tag.self_closing {
            self.pop();
        }
    }

    fn close(&mut self, name: &str) {
        if let Some(index) = self.stack.iter().rposition(|element| element.name == name) {
            while self.stack.len() > index {
                self.pop();
            }
        }
    }

    fn close_implicit(&mut self, names: &[&str], boundaries: &[&str]) {
        let target = self.stack.iter().rev().find_map(|element| {
            if names.contains(&element.name.as_str()) {
                Some(Some(element.name.clone()))
            } else if boundaries.contains(&element.name.as_str()) {
                Some(None)
            } else {
                None
            }
        });
        if let Some(Some(name)) = target {
            self.close(&name);
        }
    }

    fn pop(&mut self) {
        let Some(element) = self.stack.pop() else {
            return;
        };
        self.output.push_str(element.close);
        if self.hidden == 0 && element.block {
            self.line_break(
                if matches!(element.name.as_str(), "li" | "tr" | "dt" | "dd") {
                    1
                } else {
                    2
                },
            );
        }
        if element.hidden {
            self.hidden = self.hidden.saturating_sub(1);
        }
        if element.pre {
            self.pre = self.pre.saturating_sub(1);
        }
    }
}

fn entity(name: &str) -> Option<char> {
    if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16).ok().map(numeric_entity);
    }
    if let Some(decimal) = name.strip_prefix('#') {
        return decimal.parse::<u32>().ok().map(numeric_entity);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "bull" => '•',
        "laquo" => '«',
        "raquo" => '»',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "middot" => '·',
        "times" => '×',
        "divide" => '÷',
        "plusmn" => '±',
        "deg" => '°',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "harr" => '↔',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "thinsp" => '\u{2009}',
        "zwj" => '\u{200d}',
        "zwnj" => '\u{200c}',
        _ => return None,
    })
}

fn numeric_entity(value: u32) -> char {
    char::from_u32(value)
        .filter(|ch| *ch != '\0')
        .unwrap_or('�')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(source: &str) -> String {
        pango::parse_markup(&markup(source), '\0')
            .unwrap()
            .1
            .to_string()
    }

    #[test]
    fn visible_document_structure_and_entities_are_native_markup() {
        let html = "<!doctype html><html><head><title>hidden title</title></head><body><h1>你好 &amp; Notes</h1><p>A <strong>bold</strong> and <em>italic</em> paragraph &#x1f642;.</p><ol start='3'><li>first</li><li>second</li></ol><table><tr><th>Name</th><th>Value</th></tr><tr><td>甲</td><td>42</td></tr></table><img src='https://invalid.test/image' alt='图 &quot;一&quot;'></body></html>";
        let rendered = markup(html);
        let text = plain(html);
        assert!(rendered.contains("size=\"xx-large\""));
        assert!(rendered.contains("<b>bold</b>"));
        assert!(text.contains("你好 & Notes"));
        assert!(text.contains("3. first\n4. second"));
        assert!(text.contains("Name │ Value\n甲 │ 42"));
        assert!(text.contains("[图片 · 图 \"一\"]"));
        assert!(text.contains('🙂'));
        assert!(!text.contains("hidden title"));
        assert!(!rendered.contains("https://"));
    }

    #[test]
    fn programs_resources_and_arbitrary_pango_attributes_never_reach_output() {
        let html = "<p onclick='evil()' style='color:red'>safe</p><SCRIPT>bad()</sCrIpT><style>bad css</style><iframe src='file:///secret'>bad frame</iframe><svg><text>bad vector</text></svg><template>bad template</template><span foreground='#fff' font='200'>visible &lt;script&gt;</span><p hidden>hidden <b>also hidden</b></p><p>after</p>";
        let rendered = markup(html);
        let text = plain(html);
        assert!(text.contains("safe"));
        assert!(text.contains("visible <script>"));
        assert!(text.contains("after"));
        for unwanted in ["evil", "bad", "hidden", "foreground", "font=", "file://"] {
            assert!(!rendered.contains(unwanted), "{unwanted}");
        }
        assert_eq!(plain("before<script>unclosed <p>danger"), "before");
    }

    #[test]
    fn malformed_nesting_and_incomplete_edits_stay_parseable() {
        for html in [
            "<b>bold<i>both</b>plain</i>",
            "<p>before < unfinished",
            "<p title='a > b'>text</p>",
            "<!-- unfinished",
            "<p>\0 &unknown; &#0; &#xD800;</p>",
            "<pre>  a\n\tb &lt;x&gt;\n</pre>",
            "<input hidden><p>visible</p>",
            "a<br><br>b",
        ] {
            pango::parse_markup(&markup(html), '\0').unwrap();
        }
        assert!(plain("<pre>  a\n\tb &lt;x&gt;\n</pre>").starts_with("  a\n\tb <x>"));
        assert!(plain("<input hidden><p>visible</p>").contains("visible"));
        assert_eq!(plain("a<br><br>b"), "a\n\nb");
        assert!(plain("<ul><li>one<li>two</ul>").contains("• one\n• two"));
        assert!(plain("<table><tr><td>a<td>b<tr><td>c<td>d</table>").contains("a │ b\nc │ d"));
    }

    #[test]
    fn preview_limits_are_bounded_and_close_generated_tags() {
        assert!(markup(&"x".repeat(super::super::MAX_PREVIEW_BYTES + 1)).contains("256 KiB"));
        let nested = format!(
            "{}text{}",
            "<b>".repeat(MAX_DEPTH + 1),
            "</b>".repeat(MAX_DEPTH + 1)
        );
        let rendered = markup(&nested);
        pango::parse_markup(&rendered, '\0').unwrap();
        assert!(rendered.contains("嵌套层级"));
        // A quoted greater-than sign and hostile attribute must not split a tag.
        assert_eq!(
            plain("<img alt='a > b &amp; c' src='x'/>"),
            "[图片 · a > b & c]"
        );
    }
}
