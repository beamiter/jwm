//! Bounded source navigation for the native document palette.
use crate::preview::Format;
use jwm_markdown::highlight::{self, TokenKind};

const LIMIT: usize = 256;
const TITLE_CHARS: usize = 160;

pub(super) struct Entry {
    pub offset: usize,
    pub level: u8,
    pub title: String,
    pub kind: String,
}

#[derive(Default)]
pub(super) struct Outline {
    pub entries: Vec<Entry>,
    pub truncated: bool,
}

impl Outline {
    fn push(&mut self, offset: usize, level: u8, title: &str, kind: &str) {
        let title: String = title
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(TITLE_CHARS)
            .collect();
        if title.is_empty() {
            return;
        }
        if self.entries.len() >= LIMIT {
            self.truncated = true;
            return;
        }
        self.entries.push(Entry {
            offset,
            level,
            title,
            kind: kind.into(),
        });
    }
}

pub(super) fn parse(source: &str, format: Format) -> Outline {
    match format {
        Format::Html => html(source),
        Format::Jsx(language) | Format::Source(language) => code(source, language),
        Format::Checksums(..) => checksums(source, format),
        Format::Markdown => Outline::default(),
    }
}

fn lines(source: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    source.split_inclusive(['\r', '\n']).map(move |line| {
        let start = offset;
        offset += line.len();
        (start, line.trim_end_matches(['\r', '\n']))
    })
}

fn checksums(source: &str, format: Format) -> Outline {
    let mut result = Outline::default();
    for (offset, line) in lines(source) {
        let text = line.trim_start();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        match format.checksum_entry(text) {
            Some((name, _)) => result.push(offset, 1, name, "文件"),
            None => result.push(offset, 1, text, "格式错误"),
        }
        if result.truncated {
            break;
        }
    }
    result
}

fn masked(source: &str, language: &str) -> String {
    let mut bytes = source.as_bytes().to_owned();
    let lexical = highlight::spans(source, language);
    for (range, kind) in &lexical {
        if matches!(kind, TokenKind::Comment | TokenKind::String) {
            for byte in &mut bytes[range.clone()] {
                if !matches!(*byte, b'\n' | b'\r') {
                    *byte = b' ';
                }
            }
        }
    }
    if matches!(language, "py" | "python" | "pyi") {
        // The shared lexical reader handles ordinary quoted strings. Python
        // docstrings additionally span several logical lines.
        let mut covered = 0;
        for (range, kind) in lexical {
            if range.start < covered || kind != TokenKind::String {
                continue;
            }
            let at = range.start;
            let Some(quote) = source.as_bytes().get(at..at + 3) else {
                continue;
            };
            if quote != b"\"\"\"" && quote != b"'''" {
                continue;
            }
            let mut end = at + 3;
            while end + 2 < source.len() && &source.as_bytes()[end..end + 3] != quote {
                if source.as_bytes()[end] == b'\\' {
                    end = (end + 2).min(source.len());
                } else {
                    end += 1;
                }
            }
            end = (end + 3).min(source.len());
            for byte in &mut bytes[at..end] {
                if !matches!(*byte, b'\n' | b'\r') {
                    *byte = b' ';
                }
            }
            covered = end;
        }
    }
    String::from_utf8(bytes).expect("masking whole lexical ranges preserves UTF-8")
}

fn identifier(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let first = text.chars().next()?;
    if !(first.is_alphabetic() || matches!(first, '_' | '$')) {
        return None;
    }
    let end = text
        .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '$' | '.')))
        .unwrap_or(text.len());
    Some(&text[..end])
}

fn take_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    text.strip_prefix(keyword)
        .filter(|tail| tail.starts_with(char::is_whitespace))
}

fn after_balanced<'a>(text: &'a str, open: u8, close: u8, budget: &mut usize) -> Option<&'a str> {
    if text.as_bytes().first() != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    for (index, byte) in text.bytes().enumerate() {
        *budget = budget.checked_sub(1)?;
        if byte == open {
            depth += 1;
            if depth > 128 {
                return None;
            }
        } else if byte == close
            && !(close == b'>' && index > 0 && text.as_bytes()[index - 1] == b'=')
        {
            depth -= 1;
            if depth == 0 {
                return Some(&text[index + 1..]);
            }
        }
    }
    None
}

fn typed_arrow(text: &str, budget: &mut usize) -> bool {
    let mut depth = [0usize; 4];
    let bytes = text.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        let Some(left) = budget.checked_sub(1) else {
            return false;
        };
        *budget = left;
        if byte == b'=' && bytes.get(index + 1) == Some(&b'>') && depth == [0; 4] {
            return true;
        }
        let pair = match byte {
            b'(' => Some((0, true)),
            b')' => Some((0, false)),
            b'<' => Some((1, true)),
            b'>' if index == 0 || bytes[index - 1] != b'=' => Some((1, false)),
            b'[' => Some((2, true)),
            b']' => Some((2, false)),
            b'{' => Some((3, true)),
            b'}' => Some((3, false)),
            b';' | b'=' if depth == [0; 4] => return false,
            _ => None,
        };
        if let Some((axis, opening)) = pair {
            if opening {
                depth[axis] += 1;
                if depth[axis] > 128 {
                    return false;
                }
            } else if depth[axis] == 0 {
                return false;
            } else {
                depth[axis] -= 1;
            }
        }
    }
    false
}

fn function_value(mut text: &str, budget: &mut usize) -> bool {
    let mut limit = text.len().min(4096);
    while !text.is_char_boundary(limit) {
        limit -= 1;
    }
    text = text[..limit].trim_start();
    let mut wrapped = false;
    // The standard React wrappers still declare a navigable component. Peel
    // only these known calls, with a shared lookahead and nesting budget.
    for _ in 0..8 {
        let Some(name) = identifier(text) else { break };
        if !matches!(
            name,
            "memo" | "React.memo" | "forwardRef" | "React.forwardRef" | "lazy" | "React.lazy"
        ) {
            break;
        }
        let mut after = text[name.len()..].trim_start();
        if after.starts_with('<') {
            let Some(tail) = after_balanced(after, b'<', b'>', budget) else {
                return false;
            };
            after = tail.trim_start();
        }
        let Some(tail) = after.strip_prefix('(') else {
            return false;
        };
        text = tail.trim_start();
        wrapped = true;
    }
    if let Some(after) = take_keyword(text, "async") {
        text = after.trim_start();
    }
    if let Some(after) = text.strip_prefix("function") {
        return after.starts_with(|c: char| c.is_whitespace() || matches!(c, '(' | '*'));
    }
    if text.starts_with('<') {
        let Some(after) = after_balanced(text, b'<', b'>', budget) else {
            return false;
        };
        text = after.trim_start();
    }
    let after = if text.starts_with('(') {
        let Some(after) = after_balanced(text, b'(', b')', budget) else {
            return false;
        };
        after
    } else {
        let Some(name) = identifier(text) else {
            return false;
        };
        let after = &text[name.len()..];
        if wrapped && after.trim_start().starts_with(')') {
            return true;
        }
        after
    };
    let after = after.trim_start();
    if after.starts_with("=>") {
        return true;
    }
    after
        .strip_prefix(':')
        .is_some_and(|ty| typed_arrow(ty, budget))
}

fn code(source: &str, language: &str) -> Outline {
    let mut result = Outline::default();
    if !matches!(
        language,
        "tsx"
            | "jsx"
            | "ts"
            | "typescript"
            | "js"
            | "javascript"
            | "rs"
            | "rust"
            | "py"
            | "python"
            | "pyi"
            | "go"
    ) {
        return result;
    }
    let masked = masked(source, language);
    let mut lookahead_budget = masked.len().saturating_mul(4);
    for (start, line) in lines(&masked) {
        let mut text = line.trim_start();
        let offset = start + line.len() - text.len();
        // Peel declaration modifiers while retaining the declaration's original
        // source position. Comments and strings have already been blanked.
        loop {
            let mut next = None;
            for prefix in [
                "export",
                "default",
                "async",
                "pub",
                "pub(crate)",
                "pub(super)",
                "unsafe",
                "static",
                "declare",
                "abstract",
            ] {
                if let Some(tail) = take_keyword(text, prefix) {
                    next = Some(tail.trim_start());
                    break;
                }
            }
            if let Some(tail) = next {
                text = tail;
            } else {
                break;
            }
        }
        let keywords: &[&str] = match language {
            "py" | "python" | "pyi" => &["def", "class"],
            "rust" | "rs" => &["fn", "struct", "enum", "trait", "impl", "mod", "type"],
            "go" => &["func", "type"],
            _ => &[
                "function",
                "class",
                "interface",
                "type",
                "enum",
                "namespace",
            ],
        };
        let mut found = false;
        for keyword in keywords {
            if let Some(mut tail) = take_keyword(text, keyword) {
                if *keyword == "func" && tail.trim_start().starts_with('(') {
                    let Some(end) = tail.find(')') else {
                        break;
                    };
                    tail = &tail[end + 1..];
                }
                if let Some(name) = identifier(tail) {
                    result.push(offset, 1, name, keyword);
                    found = true;
                } else if *keyword == "function" {
                    result.push(offset, 1, "default", keyword);
                    found = true;
                }
                break;
            }
        }
        if !found
            && matches!(
                language,
                "tsx" | "jsx" | "ts" | "typescript" | "js" | "javascript"
            )
        {
            for keyword in ["const", "let", "var"] {
                if let Some(tail) = take_keyword(text, keyword)
                    && let Some(name) = identifier(tail)
                    && tail.contains('=')
                    && function_value(
                        &masked[start + line.find('=').expect("declaration assignment") + 1..],
                        &mut lookahead_budget,
                    )
                {
                    result.push(offset, 1, name, "function");
                    break;
                }
            }
        }
        if result.truncated {
            break;
        }
    }
    result
}

fn tag_end(source: &str) -> Option<usize> {
    let mut quoted = None;
    for (offset, byte) in source.bytes().enumerate().skip(1) {
        match (quoted, byte) {
            (Some(q), b) if q == b => quoted = None,
            (None, b'\'' | b'"') => quoted = Some(byte),
            (None, b'>') => return Some(offset),
            _ => (),
        }
    }
    None
}

fn hidden_attribute(mut text: &str) -> bool {
    while !text.is_empty() {
        text = text.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        let end = text
            .find(|c: char| c.is_ascii_whitespace() || c == '=' || c == '/')
            .unwrap_or(text.len());
        if end == 0 {
            return false;
        }
        let name = &text[..end];
        if name.eq_ignore_ascii_case("hidden") {
            return true;
        }
        text = text[end..].trim_start();
        if let Some(tail) = text.strip_prefix('=') {
            text = tail.trim_start();
            if let Some(quote @ ('\'' | '"')) = text.chars().next() {
                text = &text[1..];
                let end = text.find(quote).unwrap_or(text.len());
                text = &text[(end + usize::from(end < text.len()))..];
            } else {
                let end = text.find(char::is_whitespace).unwrap_or(text.len());
                text = &text[end..];
            }
        }
    }
    false
}

fn heading_name(name: &str) -> Option<u8> {
    let bytes = name.as_bytes();
    (bytes.len() == 2 && bytes[0] == b'h' && (b'1'..=b'6').contains(&bytes[1]))
        .then(|| bytes[1] - b'0')
}

fn plain_title(source: &str) -> String {
    let mut output = String::new();
    let mut cursor = 0;
    let mut count = 0;
    while cursor < source.len() && count < TITLE_CHARS {
        count += 1;
        let tail = &source[cursor..];
        if tail.starts_with('&')
            && let Some(end) = tail.bytes().take(34).position(|b| b == b';')
        {
            let name = &tail[1..end];
            let decoded = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|s| u32::from_str_radix(s, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|s| s.parse().ok()))
                    .and_then(char::from_u32),
            };
            if let Some(ch) = decoded {
                output.push(if ch.is_control() { ' ' } else { ch });
                cursor += end + 1;
                continue;
            }
        }
        let ch = tail.chars().next().unwrap();
        output.push(if ch.is_control() { ' ' } else { ch });
        cursor += ch.len_utf8();
    }
    output
}

fn html(source: &str) -> Outline {
    let lower = source.to_ascii_lowercase();
    let mut result = Outline::default();
    let mut cursor = 0;
    let mut stack: Vec<(String, bool)> = Vec::new();
    let mut active: Option<(usize, u8, String)> = None;
    while cursor < source.len() {
        let tail = &source[cursor..];
        if tail.starts_with("<!--") {
            cursor += tail.find("-->").map_or(tail.len(), |i| i + 3);
            continue;
        }
        if tail.starts_with('<') {
            let Some(end) = tag_end(tail) else { break };
            let offset = cursor;
            cursor += end + 1;
            let token = &source[offset + 1..offset + end];
            let closing = token.starts_with('/');
            let token = token.strip_prefix('/').unwrap_or(token);
            let length = token
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':'))
                .count();
            if length == 0
                || token
                    .as_bytes()
                    .get(length)
                    .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'/')
            {
                continue;
            }
            let name = token[..length].to_ascii_lowercase();
            if closing {
                if heading_name(&name).is_some()
                    && let Some((start, level, title)) = active.take()
                {
                    result.push(start, level, &plain_title(&title), &format!("H{level}"));
                }
                if let Some(index) = stack.iter().rposition(|(s, _)| s == &name) {
                    stack.truncate(index);
                }
            } else {
                if matches!(
                    name.as_str(),
                    "script"
                        | "style"
                        | "head"
                        | "template"
                        | "iframe"
                        | "object"
                        | "svg"
                        | "math"
                        | "noscript"
                ) {
                    let target = format!("</{name}");
                    let mut closed = false;
                    while let Some(end) = lower[cursor..].find(&target) {
                        cursor += end + target.len();
                        if source
                            .as_bytes()
                            .get(cursor)
                            .is_some_and(|b| *b == b'>' || b.is_ascii_whitespace())
                        {
                            let Some(end) = source[cursor..].find('>') else {
                                break;
                            };
                            cursor += end + 1;
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        break;
                    }
                    continue;
                }
                let hidden =
                    stack.last().is_some_and(|(_, h)| *h) || hidden_attribute(&token[length..]);
                if !hidden && let Some(level) = heading_name(&name) {
                    if let Some((start, level, title)) = active.take() {
                        result.push(start, level, &plain_title(&title), &format!("H{level}"));
                    }
                    active = Some((offset, level, String::new()));
                }
                if !matches!(
                    name.as_str(),
                    "br" | "hr"
                        | "img"
                        | "input"
                        | "meta"
                        | "link"
                        | "area"
                        | "base"
                        | "embed"
                        | "wbr"
                        | "source"
                        | "track"
                        | "col"
                        | "param"
                ) && !token.trim_end().ends_with('/')
                {
                    if stack.len() >= 128 {
                        break;
                    }
                    stack.push((name, hidden));
                }
            }
        } else {
            let end = tail.find('<').unwrap_or(tail.len());
            if !stack.last().is_some_and(|(_, h)| *h)
                && let Some((_, _, text)) = &mut active
            {
                // Count only the bounded heading title, even if its source body is huge.
                if text.len() < 1024 {
                    text.extend(tail[..end].chars().take(160));
                }
            }
            cursor += end;
        }
        if result.truncated {
            break;
        }
    }
    if let Some((start, level, title)) = active {
        result.push(start, level, &plain_title(&title), &format!("H{level}"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_headings_preserve_source_offsets_entities_and_incomplete_edits() {
        let source = "<!-- <h1>fake</h1> --><script></scriptx><h1>script</h1></script><div hidden><h2>hidden</h2></div>\r\n<h1 title='>'>中文 &amp; <em>title</em></h1><h3>Editing";
        let parsed = parse(source, Format::Html);
        assert_eq!(
            parsed
                .entries
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["中文 & title", "Editing"]
        );
        assert_eq!(parsed.entries[0].offset, source.find("<h1 title").unwrap());
        assert_eq!(parsed.entries[1].level, 3);
    }

    #[test]
    fn declarations_exclude_comments_templates_docstrings_and_preserve_unicode_offsets() {
        let source = "// function Fake() {}\r\nconst text = `\nfunction hidden() {}\n`;\nexport default function 面板() {}\rconst Arrow = () => 42;\ninterface Props {}\n";
        let parsed = parse(source, Format::Jsx("tsx"));
        assert_eq!(
            parsed
                .entries
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["面板", "Arrow", "Props"]
        );
        assert_eq!(
            parsed.entries[0].offset,
            source.find("export default").unwrap()
        );
        let python = "# comment containing \"\"\"\n\"\"\"\nclass Hidden:\n\"\"\"\nasync def load():\n    pass\nclass Visible:\n    pass";
        assert_eq!(
            parse(python, Format::Source("py"))
                .entries
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["load", "Visible"]
        );
        assert_eq!(
            parse(
                "pub(crate) async fn open() {}\nimpl Notes {}\nstruct State;",
                Format::Source("rs")
            )
            .entries
            .iter()
            .map(|e| e.title.as_str())
            .collect::<Vec<_>>(),
            ["open", "Notes", "State"]
        );
        let multiline = "const Panel = (\n props: Props\n): Element => <h1/>;\nconst data = 42;\nconst Next = async value => value;";
        assert_eq!(
            parse(multiline, Format::Jsx("tsx"))
                .entries
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["Panel", "Next"]
        );
        assert_eq!(
            parse(
                "func (n *Notes) Load() {}\ntype State struct {}",
                Format::Source("go")
            )
            .entries[0]
                .title,
            "Load"
        );
    }

    #[test]
    fn react_wrappers_nested_generics_and_structural_return_types_keep_component_symbols() {
        let source = "export const Nested = <T extends Record<string, unknown>,>(\n props: Props<T>\n): React.ReactElement => <section/>;\nconst MemoCard = React.memo(function Card() { return <article/>; });\nconst RefCard = memo(React.forwardRef<HTMLDivElement, Props>((props, ref) => <div/>));\nconst AliasCard = memo(ExistingCard);\nconst Result = <T extends Map<string, Array<T>>,>(input: T): {value: T} => ({value: input});\nconst NotAComponent = 42;";
        assert_eq!(
            parse(source, Format::Jsx("tsx"))
                .entries
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            ["Nested", "MemoCard", "RefCard", "AliasCard", "Result"]
        );
        let mut budget = 10000;
        assert!(!function_value("React.memo(42)", &mut budget));
        assert!(!function_value(
            "<T extends Map<string,T>>(input: T);\nconst Other = (x) => x",
            &mut budget
        ));
    }

    #[test]
    fn manifests_use_shared_parser_and_all_outlines_are_bounded() {
        let digest = "a".repeat(32);
        let source =
            format!("# comment\r\n{digest} *语音.wav\rMD5 (图像.png) = {digest}\ninvalid\n");
        let parsed = parse(&source, Format::Checksums("MD5", 32));
        assert_eq!(
            parsed
                .entries
                .iter()
                .map(|e| e.title.as_str())
                .collect::<Vec<_>>(),
            ["语音.wav", "图像.png", "invalid"]
        );
        assert_eq!(parsed.entries[2].kind, "格式错误");
        let parsed = parse(&"function f() {}\n".repeat(257), Format::Source("js"));
        assert_eq!(parsed.entries.len(), LIMIT);
        assert!(parsed.truncated);
    }
}
