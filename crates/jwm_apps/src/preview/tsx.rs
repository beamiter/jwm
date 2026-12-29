//! Static JSX structure for the native preview. No JavaScript is evaluated.

const MAX_DEPTH: usize = 128;
const MAX_CANDIDATES: usize = 128;

pub(super) fn markup(source: &str) -> String {
    if source.len() > super::MAX_PREVIEW_BYTES {
        return "预览限于 256 KiB；源文件仍可编辑和保存。".into();
    }
    match extract(source) {
        Some(html) => format!(
            "<small>JSX 静态预览 · 表达式以占位文本显示</small>\n\n{}",
            super::html::markup(&html)
        ),
        None => format!(
            "<small>未找到完整 JSX 结构；显示源代码</small>\n\n{}",
            super::code_markup(source, "tsx")
        ),
    }
}

fn escape(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

/// Searching and parsing share a budget so a sequence of malformed JSX starts
/// cannot repeatedly scan the whole remaining document.
fn extract(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let mut cursor = 0;
    let mut candidates = 0;
    let mut budget = source.len().saturating_mul(4).saturating_add(1);
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\'' | b'"' | b'`' => cursor = quoted(bytes, cursor)?,
            b'/' if bytes.get(cursor + 1) == Some(&b'/') => {
                cursor = line_comment(bytes, cursor + 2);
            }
            b'/' if bytes.get(cursor + 1) == Some(&b'*') => {
                cursor = block_comment(bytes, cursor + 2)?;
            }
            b'<' if bytes
                .get(cursor + 1)
                .is_some_and(|b| *b == b'>' || b.is_ascii_alphabetic()) =>
            {
                candidates += 1;
                if candidates > MAX_CANDIDATES || budget == 0 {
                    return None;
                }
                let mut parser = Parser {
                    source,
                    cursor,
                    budget: &mut budget,
                };
                if let Some(html) = parser.element(0) {
                    return Some(html);
                }
                cursor += 1;
            }
            _ => cursor += 1,
        }
    }
    None
}

fn quoted(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = bytes[start];
    let mut cursor = start + 1;
    while let Some(&byte) = bytes.get(cursor) {
        match byte {
            b'\\' => cursor = (cursor + 2).min(bytes.len()),
            b if b == quote => return Some(cursor + 1),
            _ => cursor += 1,
        }
    }
    None
}

fn line_comment(bytes: &[u8], mut cursor: usize) -> usize {
    while cursor < bytes.len() && bytes[cursor] != b'\n' {
        cursor += 1;
    }
    cursor
}

fn block_comment(bytes: &[u8], mut cursor: usize) -> Option<usize> {
    while cursor + 1 < bytes.len() {
        if bytes[cursor..].starts_with(b"*/") {
            return Some(cursor + 2);
        }
        cursor += 1;
    }
    None
}

struct Parser<'a, 'b> {
    source: &'a str,
    cursor: usize,
    budget: &'b mut usize,
}

impl Parser<'_, '_> {
    fn advance(&mut self, amount: usize) -> Option<()> {
        *self.budget = self.budget.checked_sub(amount)?;
        self.cursor += amount;
        Some(())
    }

    fn byte(&self) -> Option<u8> {
        self.source.as_bytes().get(self.cursor).copied()
    }

    fn spaces(&mut self) -> Option<()> {
        while self.byte().is_some_and(|b| b.is_ascii_whitespace()) {
            self.advance(1)?;
        }
        Some(())
    }

    fn name(&mut self) -> Option<String> {
        let start = self.cursor;
        while self
            .byte()
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        {
            self.advance(1)?;
        }
        (self.cursor > start).then(|| self.source[start..self.cursor].to_owned())
    }

    fn expression(&mut self) -> Option<&str> {
        self.advance(1)?; // Opening brace.
        let start = self.cursor;
        let mut depth = 1usize;
        while let Some(byte) = self.byte() {
            match byte {
                b'\'' | b'"' | b'`' => {
                    let end = quoted(self.source.as_bytes(), self.cursor)?;
                    self.advance(end - self.cursor)?;
                }
                b'/' if self.source.as_bytes().get(self.cursor + 1) == Some(&b'/') => {
                    let end = line_comment(self.source.as_bytes(), self.cursor + 2);
                    self.advance(end - self.cursor)?;
                }
                b'/' if self.source.as_bytes().get(self.cursor + 1) == Some(&b'*') => {
                    let end = block_comment(self.source.as_bytes(), self.cursor + 2)?;
                    self.advance(end - self.cursor)?;
                }
                b'{' => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return None;
                    }
                    self.advance(1)?;
                }
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        let end = self.cursor;
                        self.advance(1)?;
                        return Some(&self.source[start..end]);
                    }
                    self.advance(1)?;
                }
                _ => self.advance(1)?,
            }
        }
        None
    }

    fn element(&mut self, depth: usize) -> Option<String> {
        if depth >= MAX_DEPTH {
            *self.budget = 0;
            return None;
        }
        if self.byte() != Some(b'<') {
            return None;
        }
        self.advance(1)?;
        let fragment = self.byte() == Some(b'>');
        let name = if fragment {
            String::new()
        } else {
            self.name()?
        };
        let component = name
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_uppercase())
            || name.contains('.');
        let tag = if component { "div" } else { name.as_str() };
        let mut html = String::new();
        if !fragment {
            html.push('<');
            html.push_str(tag);
        }
        let mut self_closing = false;
        loop {
            self.spaces()?;
            match self.byte()? {
                b'>' => {
                    self.advance(1)?;
                    break;
                }
                b'/' if self.source.as_bytes().get(self.cursor + 1) == Some(&b'>') => {
                    self.advance(2)?;
                    self_closing = true;
                    break;
                }
                b'{' => {
                    self.expression()?;
                }
                _ if !fragment => {
                    let attribute = self.name()?;
                    self.spaces()?;
                    if self.byte() != Some(b'=') {
                        continue;
                    }
                    self.advance(1)?;
                    self.spaces()?;
                    match self.byte()? {
                        b'\'' | b'"' => {
                            let start = self.cursor;
                            let end = quoted(self.source.as_bytes(), start)?;
                            let value = &self.source[start + 1..end - 1];
                            self.advance(end - start)?;
                            // Only useful text attributes reach the HTML renderer.
                            if matches!(
                                attribute.as_str(),
                                "alt" | "title" | "aria-label" | "value" | "type"
                            ) {
                                html.push(' ');
                                html.push_str(&attribute);
                                html.push_str("=\"");
                                escape(value, &mut html);
                                html.push('"');
                            }
                        }
                        b'{' => {
                            self.expression()?;
                        }
                        _ => return None,
                    }
                }
                _ => return None,
            }
        }
        if !fragment {
            html.push('>');
            if component {
                html.push_str("<p><b>[");
                escape(&name, &mut html);
                html.push_str("]</b></p>");
            }
        }
        if self_closing
            || matches!(
                tag,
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
            )
        {
            if self_closing && !fragment {
                html.push_str("</");
                html.push_str(tag);
                html.push('>');
            }
            return Some(html);
        }
        loop {
            match self.byte()? {
                b'<' if self.source.as_bytes().get(self.cursor + 1) == Some(&b'/') => {
                    self.advance(2)?;
                    let close = if fragment {
                        String::new()
                    } else {
                        self.name()?
                    };
                    self.spaces()?;
                    if close != name || self.byte() != Some(b'>') {
                        return None;
                    }
                    self.advance(1)?;
                    if !fragment {
                        html.push_str("</");
                        html.push_str(tag);
                        html.push('>');
                    }
                    return Some(html);
                }
                b'<' => html.push_str(&self.element(depth + 1)?),
                b'{' => render_expression(self.expression()?, &mut html),
                _ => {
                    let start = self.cursor;
                    while self.byte().is_some_and(|b| b != b'<' && b != b'{') {
                        self.advance(1)?;
                    }
                    // JSX text uses HTML entities, decoded by the HTML renderer.
                    html.push_str(&self.source[start..self.cursor]);
                }
            }
        }
    }
}

fn render_expression(expression: &str, html: &mut String) {
    let expression = expression.trim();
    if expression.is_empty()
        || expression == "null"
        || expression == "undefined"
        || expression == "false"
        || expression == "true"
        || (expression.starts_with("/*") && expression.ends_with("*/"))
    {
        return;
    }
    if expression
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'-' | b'+' | b'e' | b'E'))
        && expression.parse::<f64>().is_ok()
    {
        escape(expression, html);
        return;
    }
    if expression.starts_with('"')
        && expression.ends_with('"')
        && let Ok(text) = serde_json::from_str::<String>(expression)
    {
        escape(&text, html);
        return;
    }
    if expression.len() >= 2
        && ((expression.starts_with('\'') && expression.ends_with('\''))
            || (expression.starts_with('`')
                && expression.ends_with('`')
                && !expression.contains("${")))
    {
        let text = &expression[1..expression.len() - 1];
        if !text.contains('\\') {
            escape(text, html);
            return;
        }
    }
    html.push_str("<code>⟦");
    let compact: String = expression.split_whitespace().collect::<Vec<_>>().join(" ");
    let label: String = compact.chars().take(60).collect();
    escape(&label, html);
    if compact.chars().count() > 60 {
        html.push('…');
    }
    html.push_str("⟧</code>");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_component_fragment_static_text_and_dynamic_placeholders() {
        let source = r#"import React from 'react';
export default function App() {
 return <><h1 title="标题">你好 &amp; JSX</h1><Card>{"可见文字"}<p>{count + 1}</p>{/* hidden */}</Card></>;
}"#;
        let html = extract(source).unwrap();
        assert!(html.contains("<h1 title=\"标题\">你好 &amp; JSX</h1>"));
        assert!(html.contains("[Card]"));
        assert!(html.contains("可见文字"));
        assert!(html.contains("⟦count + 1⟧"));
        assert!(!html.contains("hidden"));
        assert!(!html.contains("import React"));
    }

    #[test]
    fn dynamic_attributes_and_spreads_are_inert_and_literal_text_is_escaped() {
        let html = extract(r#"const App = () => <main {...props} onClick={() => {alert('x')}}><img alt="图片" src="https://example.invalid/a.png" />{"<span foreground='red'>test</span>"}{'<script>x</script>'}</main>"#).unwrap();
        assert!(html.contains("alt=\"图片\""));
        assert!(!html.contains("src="));
        assert!(!html.contains("onClick"));
        assert!(html.contains("&lt;script&gt;x&lt;/script&gt;"));
        assert!(html.contains("&lt;span foreground=&#39;red&#39;&gt;"));
    }

    #[test]
    fn ignores_quoted_fake_jsx_and_bounds_malformed_input() {
        assert_eq!(
            extract("const text = '<h1>fake</h1>'; // <p>comment</p>\n"),
            None
        );
        assert_eq!(extract("const App = () => <section><p>编辑中"), None);
        assert_eq!(
            extract("const App = () => <section><p>wrong</section>"),
            None
        );
        let nested = format!(
            "{}hello{}",
            "<div>".repeat(MAX_DEPTH + 1),
            "</div>".repeat(MAX_DEPTH + 1)
        );
        assert!(extract(&nested).is_none());
        let malformed = "<div>".repeat(10000);
        assert!(extract(&malformed).is_none());
    }

    #[test]
    fn produces_valid_pango_and_preserves_source() {
        let source = "export default () => <><h1>标题</h1><Widget />{user.name}</>";
        let original = source.to_owned();
        let rendered = markup(source);
        let (_, text, _) = pango::parse_markup(&rendered, '\0').unwrap();
        assert!(text.contains("标题"));
        assert!(text.contains("Widget"));
        assert!(text.contains("user.name"));
        assert_eq!(source, original);
        let (_, fallback, _) = pango::parse_markup(&markup("let x = 42;"), '\0').unwrap();
        assert!(fallback.contains("let x = 42;"));
    }
}
