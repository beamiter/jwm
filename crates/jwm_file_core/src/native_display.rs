//! Readable native names with an explicit representation for every invalid byte.
use std::{ffi::OsStr, fmt::Write};

fn is_plain_ascii_byte(byte: u8) -> bool {
    (b' '..=b'~').contains(&byte) && !matches!(byte, b'\\' | b'\'' | b'"')
}

pub(crate) fn is_plain_display_ascii(bytes: &[u8]) -> bool {
    bytes.iter().copied().all(is_plain_ascii_byte)
}

/// Fold displayed names for matching. Borrow ordinary UTF-8 names directly
/// and keep whole-string lowercasing for context-dependent forms such as Σ.
pub(crate) fn fold_display_name(name: &OsStr) -> String {
    if let Some(text) = name.to_str()
        && text.chars().all(|c| {
            if c.is_ascii() {
                is_plain_ascii_byte(c as u8)
            } else {
                // A debug escape always contains multiple characters.
                c.escape_debug().len() == 1
            }
        })
    {
        return text.to_lowercase();
    }
    display_native_name(name).to_lowercase()
}

/// Render a native name with explicit invalid UTF-8 bytes. Valid text uses
/// character debug escaping, and every invalid byte becomes uppercase `\xNN`.
/// A literal backslash is doubled. Filesystem operations must retain the
/// original OsStr. The returned string is intended for display.
pub fn display_native_name(name: &OsStr) -> String {
    let native = name.as_encoded_bytes();
    if is_plain_display_ascii(native) {
        return std::str::from_utf8(native)
            .expect("printable ASCII is UTF-8")
            .to_owned();
    }
    let mut display = String::with_capacity(native.len());
    for chunk in native.utf8_chunks() {
        for character in chunk.valid().chars() {
            display.extend(character.escape_debug());
        }
        for byte in chunk.invalid() {
            let _ = write!(display, "\\x{byte:02X}");
        }
    }
    display
}

/// Fold a literal query against displayed names. Explicit backslash escapes
/// remain literal, while ordinary characters such as bare quotes acquire
/// the same display escapes as the names they are meant to match.
pub fn fold_display_query(query: &str) -> String {
    if is_plain_display_ascii(query.as_bytes()) {
        return query.to_ascii_lowercase();
    }
    let mut display = String::with_capacity(query.len());
    let mut escaped = false;
    for character in query.chars() {
        if character == '\\' {
            display.push(character);
            escaped = !escaped;
        } else {
            if escaped && matches!(character, '\'' | '"') {
                display.push(character);
            } else {
                display.extend(character.escape_debug());
            }
            escaped = false;
        }
    }
    display.to_lowercase()
}

/// Test a literal substring of the display text. A query beginning with a
/// backslash cannot start on the second slash of an escaped literal pair.
/// Case folding, if desired, belongs to the caller for both inputs.
pub fn display_contains(label: &str, query: &str) -> bool {
    if !query.starts_with('\\') {
        return label.contains(query);
    }
    let mut escaped = false;
    for (start, byte) in label.bytes().enumerate() {
        if byte == b'\\' {
            if !escaped && label[start..].starts_with(query) {
                return true;
            }
            escaped = !escaped;
        } else {
            escaped = false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_and_explicit_quotes_search_the_same_display_text() {
        let name = OsStr::new("some\" OR \"literal's");
        let folded = display_native_name(name).to_lowercase();
        assert_eq!(fold_display_query(name.to_str().unwrap()), folded);
        assert_eq!(fold_display_query(r#"some\" OR \"literal\'s"#), folded);
        assert_eq!(fold_display_query(r"\xFF"), r"\xff");
        assert!(display_contains(r"a\\\x80", r"\x80"));
        assert!(!display_contains(r"a\\x80", r"\x80"));
        assert!(display_contains(r"a\\x80\x80\x90", "\\x80\\"));
    }

    #[test]
    fn folded_names_follow_display_escaping_and_contextual_case() {
        for name in [
            "预算-计划.TxT",
            "ÉCOLE",
            "ΟΣ",
            "ΟΣΑ",
            "İstanbul",
            "e\u{301}",
            "文\u{200D}字",
            "中'\\\"\n",
        ] {
            let native = OsStr::new(name);
            assert_eq!(
                fold_display_name(native),
                display_native_name(native).to_lowercase()
            );
        }
    }

    #[test]
    fn valid_text_preserves_the_existing_character_escape_rules() {
        for name in [
            "ordinary name.txt",
            "资料 École",
            "line\n\tname",
            "back\\slash",
            "\0",
            "'\"",
        ] {
            let expected = name
                .chars()
                .flat_map(char::escape_debug)
                .collect::<String>();
            assert_eq!(display_native_name(OsStr::new(name)), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_sequences_replacement_characters_and_literal_escapes_stay_distinct() {
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(
            display_native_name(OsStr::from_bytes(b"raw-\x80\xff.txt")),
            r"raw-\x80\xFF.txt"
        );
        assert_eq!(display_native_name(OsStr::new("raw-�.txt")), "raw-�.txt");
        assert_eq!(
            display_native_name(OsStr::new(r"raw-\x80.txt")),
            r"raw-\\x80.txt"
        );
        assert_eq!(
            display_native_name(OsStr::from_bytes(b"\xe4\xb8\xad\xe2\x82-\xc3\xa9")),
            "中\\xE2\\x82-é"
        );
    }
}
