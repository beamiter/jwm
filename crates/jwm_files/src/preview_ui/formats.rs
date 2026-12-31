// A 128 KiB array can grow to more than 10 MiB of indentation.
const MAX_FORMATTED_JSON: usize = 8 * jwm_file_core::TEXT_PREVIEW_LIMIT;

pub(crate) struct RenderedMarkdown {
    pub(crate) markup: String,
    pub(crate) wrap: gtk4::WrapMode,
}

impl RenderedMarkdown {
    pub(crate) fn prepare(source: &str, limit: usize) -> Option<Self> {
        let markup = jwm_markdown::pango_markup(source, limit)?;
        // Removed HTML attributes and Markdown link targets can hide spaces
        // that never reach the text view. Reuse the validation result.
        let (_, visible, _) = gtk4::pango::parse_markup(&markup, '\0').ok()?;
        Some(Self {
            markup,
            wrap: automatic_wrap(&visible),
        })
    }
}

pub(crate) fn automatic_wrap(text: &str) -> gtk4::WrapMode {
    use gtk4::glib::{Unichar, UnicodeBreakType};

    // GTK 4.6 repeatedly lays out the remaining word at every line break
    // when WordChar encounters an unbroken token. Keep the buffer intact.
    const LONG_TOKEN: usize = 4096;
    if text.len() > LONG_TOKEN
        // A long token contains a whole half-limit block at any alignment.
        // In normal prose, stop at the first space in each block.
        && text
            .as_bytes()
            .chunks_exact(LONG_TOKEN / 2)
            .any(|block| !block.iter().any(u8::is_ascii_whitespace))
        && text
            .split_ascii_whitespace()
            .filter(|word| word.len() > LONG_TOKEN)
            .any(|word| {
                // A paragraph of ideographs has its own line breaks. Let
                // Pango keep closing punctuation with the preceding text.
                word.is_ascii()
                    || word
                        .split(|ch: char| ch.break_type() == UnicodeBreakType::Ideographic)
                        .any(|run| run.len() > LONG_TOKEN)
            })
    {
        gtk4::WrapMode::Char
    } else {
        gtk4::WrapMode::WordChar
    }
}

pub(crate) fn format_json(text: &str) -> Option<String> {
    // Let serde_json validate the document without rebuilding its values.
    // A Value round trip can reorder or merge keys and round large integers.
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    // Retry an oversized result with up to six spaces per line. Each source
    // byte then costs at most eight bytes including a line break.
    indent_json(text, usize::MAX)
        .or_else(|| indent_json(text, 3))
        .filter(|pretty| pretty != text)
}

fn indent_json(text: &str, depth_limit: usize) -> Option<String> {
    let capacity = text.len().min(MAX_FORMATTED_JSON).next_power_of_two();
    let mut output = Vec::with_capacity(capacity);
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if !quoted {
            if byte.is_ascii_whitespace() {
                continue;
            }
            let previous = output.last().copied();
            let after_open = matches!(previous, Some(b'[' | b'{'));
            let closing = matches!(byte, b']' | b'}');
            if closing {
                depth = depth.checked_sub(1)?;
            }
            // Empty containers stay on one line.
            if after_open != closing || previous == Some(b',') {
                let next = output.len() + 1 + depth.min(depth_limit) * 2;
                if next >= MAX_FORMATTED_JSON {
                    return None;
                }
                output.push(b'\n');
                output.resize(next, b' ');
            } else if previous == Some(b':') {
                if output.len() + 1 >= MAX_FORMATTED_JSON {
                    return None;
                }
                output.push(b' ');
            }
            if matches!(byte, b'[' | b'{') {
                depth += 1;
            }
        }
        if byte == b'"' && !escaped {
            quoted = !quoted;
        }
        escaped = byte == b'\\' && !escaped;
        if output.len() >= MAX_FORMATTED_JSON {
            return None;
        }
        output.push(byte);
    }
    String::from_utf8(output).ok()
}

const MAX_ROWS: usize = 200;
const MAX_COLS: usize = 24;
const MAX_CELL_CHARS: usize = 32;

fn parse_delimited_row(line: &str, delimiter: char) -> Option<(Vec<String>, bool)> {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    quoted = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' && current.is_empty() {
            quoted = true;
        } else if ch == delimiter {
            cells.push(std::mem::take(&mut current));
            if cells.len() == MAX_COLS {
                // An omitted quoted field can continue onto the next line.
                // Validate quote pairs without allocating the other cells.
                if !line.matches('"').count().is_multiple_of(2) {
                    return None;
                }
                return Some((cells, true));
            }
        } else {
            current.push(ch);
        }
    }
    // The preview is line-oriented. A quoted newline cannot be rendered
    // faithfully as separate table rows, so keep the original text.
    if quoted {
        return None;
    }
    cells.push(current);
    Some((cells, false))
}

pub(crate) fn format_delimited_table(
    text: &str,
    delimiter: char,
    source_hint: Option<&str>,
) -> Option<String> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let mut rows = Vec::new();
    let mut truncated_columns = false;
    for line in lines.by_ref().take(MAX_ROWS) {
        let (cells, cropped) = parse_delimited_row(line, delimiter)?;
        truncated_columns |= cropped;
        let row = cells
            .into_iter()
            .map(|cell| {
                let mut letters = cell.trim().chars();
                let mut text: String = letters.by_ref().take(MAX_CELL_CHARS).collect();
                if letters.next().is_some() {
                    text.pop();
                    text.push('…');
                }
                text
            })
            .collect::<Vec<_>>();
        rows.push(row);
    }
    if rows.len() < 2 {
        return None;
    }
    let truncated_rows = lines.next().is_some();
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count < 2 {
        return None;
    }
    let mut widths = vec![1usize; col_count];
    for row in &rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for (r_idx, row) in rows.iter().enumerate() {
        for (c_idx, width) in widths.iter().enumerate() {
            if c_idx > 0 {
                out.push_str(" │ ");
            }
            let val = row.get(c_idx).map_or("", String::as_str);
            out.push_str(val);
            let pad = width.saturating_sub(val.chars().count());
            for _ in 0..pad {
                out.push(' ');
            }
        }
        out.push('\n');
        if r_idx == 0 {
            for (c_idx, width) in widths.iter().enumerate() {
                if c_idx > 0 {
                    out.push_str("─┼─");
                }
                for _ in 0..*width {
                    out.push('─');
                }
            }
            out.push('\n');
        }
    }
    if truncated_rows || truncated_columns {
        let limit = match (truncated_rows, truncated_columns) {
            (true, true) => format!("{MAX_ROWS} 行、{MAX_COLS} 列"),
            (true, false) => format!("{MAX_ROWS} 行"),
            _ => format!("{MAX_COLS} 列"),
        };
        out.push_str(&format!(
            "\n…（仅表格化展示前 {limit}{}）\n",
            source_hint.unwrap_or_default()
        ));
    }
    Some(out)
}
