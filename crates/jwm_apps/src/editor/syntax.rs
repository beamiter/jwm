//! Lexical source accents shared by the editable and read-only native layouts.
use crate::ui;
use jwm_markdown::highlight::{self, TokenKind};
use std::ops::Range;

const MAX_SOURCE_BYTES: usize = 256 * 1024;
const MAX_TOKEN_SPANS: usize = 4096;

pub(crate) fn palette_key() -> [u64; 12] {
    let colors = [ui::canvas(), ui::text_color(), ui::muted(), ui::accent()];
    let mut key = [0; 12];
    for (index, (red, green, blue)) in colors.into_iter().enumerate() {
        key[index * 3] = red.to_bits();
        key[index * 3 + 1] = green.to_bits();
        key[index * 3 + 2] = blue.to_bits();
    }
    key
}

/// Byte-indexed attributes leave the original UTF-8 text and Pango caret map intact.
/// Larger documents deliberately retain their ordinary editable presentation.
pub(crate) fn attributes(source: &str, language: &str) -> pango::AttrList {
    let attributes = pango::AttrList::new();
    let palette = palette();
    for (range, kind) in spans(source, language) {
        let (red, green, blue) = palette[token_index(kind)];
        let component = |value: f64| (value.clamp(0., 1.) * 65535.).round() as u16;
        let mut attribute =
            pango::AttrColor::new_foreground(component(red), component(green), component(blue));
        attribute.set_start_index(range.start as u32);
        attribute.set_end_index(range.end as u32);
        attributes.insert(attribute);
    }
    attributes
}

/// Escaped source with the same bounded lexical accents as the editor.
/// The host supplies a monospace container and includes `palette_key()` in
/// its rendering cache. Unsupported or excessive token counts stay plain.
pub(crate) fn code_markup(source: &str, language: &str) -> String {
    use std::fmt::Write;
    let palette = palette();
    let mut output = String::with_capacity(source.len());
    let mut cursor = 0;
    for (range, kind) in spans(source, language) {
        escape_into(&mut output, &source[cursor..range.start]);
        let (red, green, blue) = palette[token_index(kind)];
        let component = |value: f64| (value.clamp(0., 1.) * 255.).round() as u8;
        let _ = write!(
            output,
            "<span foreground=\"#{:02x}{:02x}{:02x}\">",
            component(red),
            component(green),
            component(blue)
        );
        escape_into(&mut output, &source[range.clone()]);
        output.push_str("</span>");
        cursor = range.end;
    }
    escape_into(&mut output, &source[cursor..]);
    output
}

fn token_index(kind: TokenKind) -> usize {
    match kind {
        TokenKind::Comment => 0,
        TokenKind::String => 1,
        TokenKind::Number => 2,
        TokenKind::Keyword => 3,
    }
}

fn escape_into(output: &mut String, source: &str) {
    for ch in source.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            ch if (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
                || matches!(ch, '\u{fffe}' | '\u{ffff}') =>
            {
                output.push('�')
            }
            ch => output.push(ch),
        }
    }
}

fn mix(left: ui::Color, right: ui::Color, amount: f64) -> ui::Color {
    (
        left.0 * (1. - amount) + right.0 * amount,
        left.1 * (1. - amount) + right.1 * amount,
        left.2 * (1. - amount) + right.2 * amount,
    )
}

fn luminance(color: ui::Color) -> f64 {
    let linear = |value: f64| {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.0) + 0.7152 * linear(color.1) + 0.0722 * linear(color.2)
}

fn contrast(left: ui::Color, right: ui::Color) -> f64 {
    let left = luminance(left);
    let right = luminance(right);
    (left.max(right) + 0.05) / (left.min(right) + 0.05)
}

fn palette() -> [ui::Color; 4] {
    let background = ui::canvas();
    let foreground = ui::text_color();
    let light = luminance(background) > 0.4;
    let string = if light {
        (0.08, 0.40, 0.19)
    } else {
        (0.57, 0.84, 0.65)
    };
    let number = if light {
        (0.58, 0.28, 0.05)
    } else {
        (0.96, 0.75, 0.47)
    };
    let mut colors = [
        ui::muted(),
        mix(string, foreground, 0.15),
        mix(number, foreground, 0.15),
        ui::accent(),
    ];
    // Honor the user's foreground and accent overrides. Move low-contrast
    // accents toward their chosen text color without altering source geometry.
    let target = 4.5_f64.min(contrast(foreground, background));
    for color in &mut colors {
        let initial = *color;
        for step in 0..=16 {
            *color = mix(initial, foreground, step as f64 / 16.);
            if contrast(*color, background) >= target {
                break;
            }
        }
    }
    colors
}

fn spans(source: &str, language: &str) -> Vec<(Range<usize>, TokenKind)> {
    if source.len() > MAX_SOURCE_BYTES {
        return Vec::new();
    }
    let tokens = match language {
        "html" | "htm" | "xml" | "svg" => html_spans(source),
        "md5" => checksum_spans(source),
        "tsx" | "jsx" => jsx_spans(source, language),
        _ => highlight::spans(source, language),
    };
    if tokens.len() > MAX_TOKEN_SPANS {
        Vec::new()
    } else {
        tokens
    }
}

struct JsxScanner<'a> {
    source: &'a str,
    lexical: &'a [(Range<usize>, TokenKind)],
    lexical_index: usize,
    cursor: usize,
}

struct JsxTag {
    name: Range<usize>,
    attributes: Vec<Range<usize>>,
    closing: bool,
    self_closing: bool,
}

impl JsxScanner<'_> {
    fn byte(&self) -> Option<u8> {
        self.source.as_bytes().get(self.cursor).copied()
    }

    fn protected(&mut self) -> bool {
        while self
            .lexical
            .get(self.lexical_index)
            .is_some_and(|(range, _)| range.end <= self.cursor)
        {
            self.lexical_index += 1;
        }
        if let Some((range, TokenKind::Comment | TokenKind::String)) =
            self.lexical.get(self.lexical_index)
            && range.contains(&self.cursor)
        {
            self.cursor = range.end;
            return true;
        }
        false
    }

    fn spaces(&mut self) {
        while self.byte().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.cursor += 1;
        }
    }

    fn name(&mut self) -> Option<Range<usize>> {
        let start = self.cursor;
        for ch in self.source[start..].chars() {
            if !(ch.is_alphanumeric() || matches!(ch, '_' | '$' | '-' | ':' | '.')) {
                break;
            }
            self.cursor += ch.len_utf8();
        }
        (self.cursor > start).then_some(start..self.cursor)
    }

    fn expression(&mut self) -> bool {
        let mut depth = 0;
        while let Some(byte) = self.byte() {
            if self.protected() {
                continue;
            }
            self.cursor += 1;
            if byte == b'{' {
                depth += 1;
            }
            if byte == b'}' {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
        }
        false
    }

    // Consumes each candidate once, including malformed edits. Only complete
    // self-closing or paired elements receive supplemental name accents.
    fn tag(&mut self) -> Option<JsxTag> {
        self.cursor += 1;
        let closing = self.byte() == Some(b'/');
        self.cursor += usize::from(closing);
        let first = self.source[self.cursor..].chars().next()?;
        if !(first.is_alphabetic() || matches!(first, '_' | '$')) {
            return None;
        }
        let name = self.name()?;
        let mut names = vec![name.clone()];
        loop {
            let before_space = self.cursor;
            self.spaces();
            match self.byte()? {
                b'>' => {
                    self.cursor += 1;
                    // `<T>(value)` is a type assertion or generic declaration.
                    if !closing && self.source[self.cursor..].trim_start().starts_with('(') {
                        return None;
                    }
                    return Some(JsxTag {
                        name,
                        attributes: names,
                        closing,
                        self_closing: false,
                    });
                }
                b'/' if !closing && self.source.as_bytes().get(self.cursor + 1) == Some(&b'>') => {
                    self.cursor += 2;
                    return Some(JsxTag {
                        name,
                        attributes: names,
                        closing: false,
                        self_closing: true,
                    });
                }
                b'{' if !closing => {
                    self.expression().then_some(())?;
                }
                _ if !closing && self.cursor > before_space => {
                    let attribute = self.name()?;
                    if matches!(&self.source[attribute.clone()], "extends" | "keyof") {
                        return None;
                    }
                    names.push(attribute);
                    if names.len() > MAX_TOKEN_SPANS {
                        return None;
                    }
                    let end = self.cursor;
                    self.spaces();
                    if self.byte() == Some(b'=') {
                        self.cursor += 1;
                        self.spaces();
                        match self.byte()? {
                            b'\'' | b'"' => {
                                self.protected().then_some(())?;
                            }
                            b'{' => {
                                self.expression().then_some(())?;
                            }
                            _ => return None,
                        }
                    } else {
                        self.cursor = end;
                    }
                }
                _ => return None,
            }
        }
    }
}

fn jsx_spans(source: &str, language: &str) -> Vec<(Range<usize>, TokenKind)> {
    let lexical = highlight::spans(source, language);
    if lexical.len() > MAX_TOKEN_SPANS {
        return Vec::new();
    }
    let mut scanner = JsxScanner {
        source,
        lexical: &lexical,
        lexical_index: 0,
        cursor: 0,
    };
    let mut names: Vec<(Range<usize>, bool)> = Vec::new();
    let mut stack: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    while scanner.cursor < source.len() {
        if scanner.protected() {
            continue;
        }
        match scanner.byte() {
            Some(b'<') => {
                let Some(JsxTag {
                    name,
                    attributes,
                    closing,
                    self_closing,
                }) = scanner.tag()
                else {
                    continue;
                };
                if closing {
                    if let Some(index) = stack
                        .iter()
                        .rposition(|(open, _)| source[open.clone()] == source[name.clone()])
                    {
                        for entry in &mut names[stack[index].1.clone()] {
                            entry.1 = true;
                        }
                        names.push((name, true));
                        stack.truncate(index);
                    }
                } else {
                    let start = names.len();
                    names.extend(attributes.into_iter().map(|name| (name, self_closing)));
                    if !self_closing && stack.len() < 128 {
                        stack.push((name, start..names.len()));
                    }
                }
                if names.len() + lexical.len() > MAX_TOKEN_SPANS {
                    return Vec::new();
                }
            }
            Some(b'{') if !stack.is_empty() => {
                scanner.expression();
            }
            _ => scanner.cursor += source[scanner.cursor..].chars().next().unwrap().len_utf8(),
        }
    }
    // Both streams are already in source order. Existing lexical categories
    // take precedence, including keywords within type-like candidate tags.
    let mut result = Vec::new();
    let mut lexical = lexical.into_iter().peekable();
    for (range, active) in names {
        if !active {
            continue;
        }
        while lexical
            .peek()
            .is_some_and(|(token, _)| token.start < range.end)
        {
            result.push(lexical.next().unwrap());
        }
        if result
            .last()
            .is_none_or(|(token, _): &(Range<usize>, TokenKind)| token.end <= range.start)
        {
            result.push((range, TokenKind::Keyword));
        }
    }
    result.extend(lexical);
    result
}

fn html_spans(source: &str) -> Vec<(Range<usize>, TokenKind)> {
    let mut result = Vec::new();
    let mut cursor = 0;
    while cursor < source.len() {
        if result.len() > MAX_TOKEN_SPANS {
            return Vec::new();
        }
        let tail = &source[cursor..];
        if tail.starts_with("<!--") {
            let length = tail.find("-->").map_or(tail.len(), |end| end + 3);
            result.push((cursor..cursor + length, TokenKind::Comment));
            cursor += length;
        } else if tail.starts_with('<') {
            cursor += 1;
            if source.as_bytes().get(cursor) == Some(&b'/') {
                cursor += 1;
            }
            let start = cursor;
            while source.as_bytes().get(cursor).is_some_and(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'_' | b'!')
            }) {
                cursor += 1;
            }
            if cursor > start {
                result.push((start..cursor, TokenKind::Keyword));
            }
            while cursor < source.len() {
                match source.as_bytes()[cursor] {
                    b'>' => {
                        cursor += 1;
                        break;
                    }
                    quote @ (b'\'' | b'"') => {
                        let start = cursor;
                        cursor += 1;
                        while cursor < source.len() && source.as_bytes()[cursor] != quote {
                            cursor += 1;
                        }
                        cursor += usize::from(cursor < source.len());
                        result.push((start..cursor, TokenKind::String));
                    }
                    _ => cursor += 1,
                }
            }
        } else if tail.starts_with('&') {
            if let Some(end) = tail.bytes().take(34).position(|byte| byte == b';') {
                result.push((cursor..cursor + end + 1, TokenKind::Number));
                cursor += end + 1;
            } else {
                cursor += 1;
            }
        } else {
            cursor += tail.chars().next().unwrap().len_utf8();
        }
    }
    result
}

fn checksum_spans(source: &str) -> Vec<(Range<usize>, TokenKind)> {
    let mut result = Vec::new();
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        if result.len() > MAX_TOKEN_SPANS {
            return Vec::new();
        }
        let trimmed = line.trim_start();
        let start = offset + line.len() - trimmed.len();
        if trimmed.starts_with('#') {
            result.push((
                start..offset + line.trim_end_matches(['\r', '\n']).len(),
                TokenKind::Comment,
            ));
        } else {
            let hash_start = if trimmed
                .as_bytes()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"MD5 "))
            {
                trimmed.rfind(" = ").map(|index| index + 3)
            } else {
                Some(0)
            };
            if let Some(hash_start) = hash_start {
                let tail = &trimmed[hash_start..];
                let length = tail.bytes().take_while(u8::is_ascii_hexdigit).count();
                if length == 32 && tail.as_bytes().get(32).is_none_or(u8::is_ascii_whitespace) {
                    result.push((
                        start + hash_start..start + hash_start + 32,
                        TokenKind::Number,
                    ));
                }
            }
        }
        offset += line.len();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_spans_are_utf8_aligned_and_bounded_for_all_formats() {
        for (language, source) in [
            ("html", "<!-- 中文 --><h1 title='α'>你好 &amp; 🙂</h1>"),
            ("tsx", "const 问候 = <p title=\"中文\">你好</p>; // text"),
            ("rs", "let café = \"🙂\";"),
            (
                "md5",
                "# 校验清单\n0123456789abcdef0123456789abcdef  中文.txt\nMD5 (one) = abcdef0123456789abcdef0123456789\n",
            ),
        ] {
            let tokens = spans(source, language);
            assert!(!tokens.is_empty(), "{language}");
            let mut end = 0;
            for (range, _) in tokens {
                assert!(range.start >= end && range.start < range.end);
                assert!(source.is_char_boundary(range.start) && source.is_char_boundary(range.end));
                end = range.end;
            }
        }
        assert!(spans(&"x".repeat(MAX_SOURCE_BYTES + 1), "rs").is_empty());
        assert!(spans("<b>literal</b>", "unknown").is_empty());
    }

    #[test]
    fn checksum_highlighting_requires_complete_hashes() {
        let source = "0123456789abcdef0123456789abcdef  file\n0123456789abcdef0123456789abcdeff00 invalid\nMD5 (file) = abcdef0123456789abcdef0123456789\n";
        let tokens = spans(source, "md5");
        assert_eq!(tokens.len(), 2);
        assert!(
            tokens
                .iter()
                .all(|(range, kind)| range.len() == 32 && *kind == TokenKind::Number)
        );
    }

    #[test]
    fn code_markup_preserves_unicode_and_escapes_plain_fallbacks() {
        for language in ["tsx", "html", "unknown"] {
            let source = "const 问候 = <p title=\"中文\">你好 & 🙂</p>;\n";
            let rendered = code_markup(source, language);
            let (_, text, _) = pango::parse_markup(&rendered, '\0').unwrap();
            assert_eq!(text.as_str(), source);
            assert!(!rendered.contains("<tt>"));
        }
        let rendered = code_markup("<&>\0\u{fffe}\u{ffff}", "unknown");
        assert_eq!(
            pango::parse_markup(&rendered, '\0').unwrap().1.as_str(),
            "<&>���"
        );
    }

    #[test]
    fn excessive_token_counts_use_complete_plain_source() {
        for (source, language) in [
            ("let x = 1;\n".repeat(MAX_TOKEN_SPANS), "rs"),
            ("<b title='中'>文</b>".repeat(MAX_TOKEN_SPANS), "html"),
        ] {
            assert!(spans(&source, language).is_empty());
            let rendered = code_markup(&source, language);
            assert!(!rendered.contains("<span"));
            assert_eq!(
                pango::parse_markup(&rendered, '\0').unwrap().1.as_str(),
                source
            );
        }
    }

    #[test]
    fn jsx_names_add_accents_without_overriding_lexical_or_dynamic_tokens() {
        let source = "const node = <UI.Card title=\"中文\" disabled value={count < limit ? 'yes' : 42}><span data-label='图'>你好</span>{items.map(x => <Dynamic prop={x}/>)}</UI.Card>; // <Hidden attr='x'/>";
        let tokens = spans(source, "tsx");
        for word in [
            "UI.Card",
            "title",
            "disabled",
            "value",
            "span",
            "data-label",
        ] {
            let start = source.find(word).unwrap();
            assert!(
                tokens.contains(&(start..start + word.len(), TokenKind::Keyword)),
                "{word}"
            );
        }
        for token in highlight::spans(source, "tsx") {
            assert!(
                tokens.contains(&token),
                "lexical token was replaced {token:?}"
            );
        }
        for word in ["Dynamic", "prop", "limit"] {
            let start = source.find(word).unwrap();
            assert!(
                !tokens.iter().any(|(range, _)| range.start == start),
                "dynamic token {word}"
            );
        }
        let mut end = 0;
        for (range, _) in tokens {
            assert!(
                range.start >= end
                    && source.is_char_boundary(range.start)
                    && source.is_char_boundary(range.end)
            );
            end = range.end;
        }
    }

    #[test]
    fn jsx_accents_leave_comparisons_assertions_and_generics_lexically_unchanged() {
        for source in [
            "const compare = a < b && c > d;",
            "const identity = <T,>(value: T): T => value;",
            "const identity = <T extends Record<string, unknown>>(value: T) => value;",
            "const asserted = <Element>value; const call = fn<Type>(value);",
            "const quoted = '<Fake attr=\"x\"/>'; /* <Comment/> */",
        ] {
            assert_eq!(
                spans(source, "tsx"),
                highlight::spans(source, "tsx"),
                "{source}"
            );
        }
        let source = "const generic = <T,>(value: T) => value; const node = <Panel title='中文'/>;";
        assert!(
            spans(source, "jsx")
                .iter()
                .any(|(range, kind)| &source[range.clone()] == "Panel"
                    && *kind == TokenKind::Keyword)
        );
    }
}
