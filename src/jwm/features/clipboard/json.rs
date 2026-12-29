//! Reflow validated JSON by changing only the gaps between original tokens.
//! Never decode a number, rewrite an escape or collect members into a map.
use super::{ClipboardAction, JsonKind, MAX_TEXT_BYTES};

pub(super) fn copy(text: &str, action: ClipboardAction) -> Option<String> {
    if text.len() > MAX_TEXT_BYTES {
        return None;
    }
    JsonKind::parse(text)?;
    let pretty = action == ClipboardAction::FormatJson;
    let mut out = String::with_capacity(text.len());
    let available = layout(text, Some((&mut out, pretty)));
    available[usize::from(!pretty)].then_some(out)
}

// A single iterative pass checks both formats. In the picker only the two
// flags survive. Activation follows the same rules and emits the chosen one.
pub(super) fn layout(text: &str, mut output: Option<(&mut String, bool)>) -> [bool; 2] {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut previous = 0;
    let mut pretty_len = 0usize;
    let mut format = false;
    let mut compact = false;
    while i < bytes.len() {
        let gap = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        compact |= gap != i;
        if i == bytes.len() {
            format = true;
            break;
        }
        let start = i;
        let first = bytes[start];
        i += 1;
        match first {
            b'"' => {
                // The caller already validated every escape and closing quote.
                while let Some(offset) = memchr::memchr2(b'"', b'\\', &bytes[i..]) {
                    i += offset + 1;
                    if bytes[i - 1] == b'"' {
                        break;
                    }
                    i += 1;
                }
            }
            b'{' | b'[' | b',' | b':' => {}
            b'}' | b']' => depth -= 1,
            _ => {
                while i < bytes.len()
                    && !matches!(bytes[i], b',' | b'}' | b']')
                    && !bytes[i].is_ascii_whitespace()
                {
                    i += 1;
                }
            }
        }
        let open = matches!(previous, b'{' | b'[');
        let close = matches!(first, b'}' | b']');
        let newline = previous == b',' || open != close;
        let spaces = if newline {
            depth * 2
        } else {
            usize::from(previous == b':')
        };
        let prefix = usize::from(newline) + spaces;
        let gap_bytes = &bytes[gap..start];
        format |= gap_bytes.len() != prefix
            || (newline && gap_bytes.first() != Some(&b'\n'))
            || gap_bytes[usize::from(newline)..].iter().any(|&b| b != b' ');
        // Saturate even on 32-bit hosts for deeply nested arrays.
        pretty_len = pretty_len.saturating_add(prefix + i - start);
        if let Some((out, pretty)) = &mut output {
            if *pretty {
                if pretty_len > MAX_TEXT_BYTES {
                    return [false; 2];
                }
                if newline {
                    out.push('\n');
                }
                out.extend(std::iter::repeat_n(' ', spaces));
            }
            out.push_str(&text[start..i]);
        }
        if matches!(first, b'{' | b'[') {
            depth += 1;
        }
        previous = first;
    }
    [format && pretty_len <= MAX_TEXT_BYTES, compact]
}

#[cfg(test)]
mod tests {
    use super::super::{ClipboardHistory, variant};
    use super::*;
    use ClipboardAction::{CompactJson, Dedent, FormatJson, JoinLines, UniqueLines};

    #[test]
    fn reflow_preserves_the_exact_tokens_even_when_decoding_would_lose_data() {
        let original = r#"  {"z" : 900719925474099312345, "z": -0.000e+999, "\u0061" :[{}, [ ], "中 , : [ ] \"\\\/\n\uD800",true,null]} "#;
        let compact = r#"{"z":900719925474099312345,"z":-0.000e+999,"\u0061":[{},[],"中 , : [ ] \"\\\/\n\uD800",true,null]}"#;
        let pretty = r#"{
  "z": 900719925474099312345,
  "z": -0.000e+999,
  "\u0061": [
    {},
    [],
    "中 , : [ ] \"\\\/\n\uD800",
    true,
    null
  ]
}"#;
        assert_eq!(variant(original, FormatJson).as_deref(), Some(pretty));
        assert_eq!(variant(original, CompactJson).as_deref(), Some(compact));
        assert_eq!(variant(compact, FormatJson).as_deref(), Some(pretty));
        assert_eq!(variant(pretty, CompactJson).as_deref(), Some(compact));
        assert_eq!(variant(pretty, FormatJson), None);
        assert_eq!(variant(compact, CompactJson), None);
    }

    #[test]
    fn preview_only_offers_safe_changes_and_preserves_all_multiline_keys() {
        let raw = "  [\r\n    1,\r\n    1,\r\n    2\r\n  ]";
        let mut history = ClipboardHistory::new();
        history.record(raw, 1);
        let entry = &history.entries[0];
        assert!(entry.search.json_actions.get().is_none());
        let detail = history.detail(entry.id, raw.find('2').unwrap()).unwrap();
        assert_eq!(detail.category, "Original JSON");
        let preview = detail.clipboard.unwrap();
        assert_eq!(entry.search.json_actions.get(), Some(&[true, true]));
        for (i, action) in [JoinLines, Dedent, UniqueLines, FormatJson, CompactJson]
            .into_iter()
            .enumerate()
        {
            assert_eq!(preview.action(i), Some(action));
        }
        assert_eq!(preview.action(5), None);
        assert_eq!(variant(raw, CompactJson).as_deref(), Some("[1,1,2]"));
        assert_eq!(
            history.detail(entry.id, 0).unwrap().clipboard.unwrap(),
            preview
        );
        for (text, flags) in [
            ("[1]", [true, false]),
            ("[\n  1\n]", [false, true]),
            ("[ \n ]", [true, true]),
        ] {
            history.record(text, 2);
            let detail = history.detail(history.entries[0].id, 0).unwrap();
            assert_eq!(detail.clipboard.unwrap().json, flags);
        }
    }

    #[test]
    fn invalid_scalar_and_unchanged_json_cannot_be_activated() {
        for text in [
            "{}",
            "[]",
            "1 ",
            " true ",
            r#""[ ]""#,
            "[1,]",
            "[ 1 ] [2]",
            r#"{"key":"\q"}"#,
            "[\u{a0}]",
        ] {
            assert_eq!(variant(text, FormatJson), None, "{text:?}");
            assert_eq!(variant(text, CompactJson), None, "{text:?}");
        }
    }

    #[test]
    fn indentation_budget_counts_bytes_and_extreme_nesting_still_compacts() {
        let payload = "界".repeat((MAX_TEXT_BYTES - 8) / 3);
        let tail = "x".repeat(MAX_TEXT_BYTES - 8 - payload.len());
        let exact = format!(r#"["{payload}{tail}"]"#);
        assert_eq!(variant(&exact, FormatJson).unwrap().len(), MAX_TEXT_BYTES);
        let above = format!(r#"["{payload}{tail}x"]"#);
        assert_eq!(variant(&above, FormatJson), None);
        let depth = MAX_TEXT_BYTES / 2 - 1;
        let deep = format!("{}  {}", "[".repeat(depth), "]".repeat(depth));
        assert_eq!(layout(&deep, None), [false, true]);
        assert_eq!(variant(&deep, FormatJson), None);
        assert_eq!(variant(&deep, CompactJson).unwrap().len(), 2 * depth);
        assert_eq!(variant(&(deep + " "), CompactJson), None);
    }
}
