//! Bounded lexical accents for explicitly named fenced languages. Never executes code.
use super::push_escaped;
pub(super) fn supported(info: &str) -> bool {
    family(info).is_some()
}
fn family(info: &str) -> Option<u8> {
    Some(
        match info
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "rust" | "rs" => 0,
            "python" | "py" => 1,
            "javascript" | "js" | "typescript" | "ts" | "jsx" | "tsx" | "c" | "cpp" | "c++"
            | "java" | "go" => 2,
            "json" => 3,
            "sql" => 4,
            "bash" | "sh" | "shell" => 5,
            _ => return None,
        },
    )
}
pub(super) fn render(source: &str, info: &str) -> String {
    let Some(kind) = family(info) else {
        let mut out = String::new();
        push_escaped(&mut out, source);
        return out;
    };
    if source.len() > 64 * 1024 {
        let mut out = String::new();
        push_escaped(&mut out, source);
        return out;
    }
    let mut out = String::new();
    let mut at = 0;
    while at < source.len() {
        let tail = &source[at..];
        let ch = tail.chars().next().unwrap();
        let (length, style) = if ((kind == 1 || kind == 5) && tail.starts_with('#'))
            || ((kind == 0 || kind == 2) && tail.starts_with("//"))
            || (kind == 4 && tail.starts_with("--"))
        {
            (tail.find('\n').unwrap_or(tail.len()), 1)
        } else if (kind == 0 || kind == 2) && tail.starts_with("/*") {
            (tail[2..].find("*/").map_or(tail.len(), |end| end + 4), 1)
        } else if kind == 0
            && ch == '\''
            && tail[1..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_alphabetic() || ch == '_')
            && tail.chars().nth(2) != Some('\'')
        {
            (1, 0)
        } else if matches!(ch, '\'' | '"' | '`') && !(kind == 3 && ch != '"') {
            let mut end = ch.len_utf8();
            let mut escaped = false;
            for next in tail[end..].chars() {
                end += next.len_utf8();
                if escaped {
                    escaped = false;
                } else if next == '\\' {
                    escaped = true;
                } else if next == ch {
                    break;
                }
            }
            (end, 2)
        } else if ch.is_ascii_digit() {
            (
                tail.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_'))
                    .unwrap_or(tail.len()),
                3,
            )
        } else if ch.is_alphabetic() || ch == '_' {
            let end = tail
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(tail.len());
            let word = &tail[..end];
            let normalized = if kind == 4 {
                word.to_ascii_lowercase()
            } else {
                word.to_owned()
            };
            let keywords = match kind {
                0 => {
                    "fn let mut pub use mod impl trait struct enum match if else for while loop return async await move self Self const static true false None Some Ok Err unsafe where type"
                }
                1 => {
                    "def class return import from as if elif else for while in is not and or True False None with try except finally raise yield lambda pass async await"
                }
                2 => {
                    "function const let var class public private static void int return if else for while switch case break continue new import export default async await true false null undefined package func type struct interface"
                }
                3 => "true false null",
                4 => {
                    "select from where join left right inner outer on as group by order having limit insert into values update set delete create table index null true false and or not is distinct union"
                }
                _ => {
                    "if then else elif fi for in do done while case esac function export local readonly return exit"
                }
            };
            (
                end,
                if keywords
                    .split_whitespace()
                    .any(|keyword| keyword == normalized)
                {
                    4
                } else {
                    0
                },
            )
        } else {
            (ch.len_utf8(), 0)
        };
        let token = &source[at..at + length];
        let open = match style {
            1 => "<span foreground=\"#9aa9bd\" style=\"italic\">",
            2 => "<span foreground=\"#91d6a5\">",
            3 => "<span foreground=\"#f4c078\">",
            4 => "<span foreground=\"#c7a5ff\" weight=\"bold\">",
            _ => "",
        };
        out.push_str(open);
        push_escaped(&mut out, token);
        if style != 0 {
            out.push_str("</span>");
        }
        at += length;
        if out.len() > 256 * 1024 {
            let mut plain = String::new();
            push_escaped(&mut plain, source);
            return plain;
        }
    }
    out
}
