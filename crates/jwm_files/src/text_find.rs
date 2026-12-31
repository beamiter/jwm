//! Read-only literal search in displayed documents. GTK uses character
//! offsets. PDF evidence and word bounds refer to the original UTF-8 bytes.
use std::ops::Range;

pub(crate) fn character_ranges(text: &str, query: &str) -> Vec<(i32, i32)> {
    find(
        text,
        query,
        |_| 1,
        |range| (range.start as i32, range.end as i32),
    )
}

pub(crate) fn byte_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    find(text, query, char::len_utf8, std::convert::identity)
}

fn lowercase(ch: char) -> impl Iterator<Item = char> {
    // A final sigma and a medial sigma can both come from uppercase Σ.
    ch.to_lowercase().map(|ch| if ch == 'ς' { 'σ' } else { ch })
}

fn fold(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.chars().flat_map(lowercase).collect()
    }
}

fn find<T>(
    text: &str,
    query: &str,
    width: impl Fn(char) -> usize,
    convert: impl Fn(Range<usize>) -> T,
) -> Vec<T> {
    if text.is_empty() || query.is_empty() {
        return Vec::new();
    }
    let needle = fold(query);
    let folded = fold(text);
    let matches = folded.match_indices(&needle);
    if text.is_ascii() {
        return matches
            .map(|(start, hit)| convert(start..start + hit.len()))
            .collect();
    }

    // match_indices yields non-overlapping matches in order. Walk the
    // original only as far as the last match, without allocating an offset
    // table for the entire document. Either end can fall inside an expansion
    // such as İ -> i + combining dot. Include the whole source character.
    let mut chars = text.chars();
    let mut folded_end = 0;
    let mut source = 0..0;
    let mut original = |offset| {
        while offset >= folded_end {
            let ch = chars.next().expect("offset in lowercase text");
            folded_end += lowercase(ch).map(char::len_utf8).sum::<usize>();
            source = source.end..source.end + width(ch);
        }
        source.clone()
    };
    matches
        .map(|(start, hit)| {
            let first = original(start);
            let last = original(start + hit.len() - 1);
            convert(first.start..last.end)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ranges_keep_original_unicode_text_and_character_breaks() {
        for (text, query, expected) in [
            ("K\nK", "k", vec!["K", "K"]),
            ("İ中\r\n🦀I\u{307}中", "İ中", vec!["İ中", "I\u{307}中"]),
            ("İ中\r\n🦀", "中\r\n🦀", vec!["中\r\n🦀"]),
            ("İ", "i", vec!["İ"]),
            ("Σσς", "Σ", vec!["Σ", "σ", "ς"]),
            ("aAaAa", "aa", vec!["aA", "aA"]),
            ("K", "K", vec!["K"]),
            ("", "a", vec![]),
            ("abc", "", vec![]),
        ] {
            let bytes = byte_ranges(text, query);
            let chars = character_ranges(text, query);
            assert_eq!(bytes.len(), chars.len());
            assert_eq!(
                bytes.iter().map(|r| &text[r.clone()]).collect::<Vec<_>>(),
                expected
            );
            for (bytes, (start, end)) in bytes.into_iter().zip(chars) {
                assert_eq!(text[..bytes.start].chars().count(), start as usize);
                assert_eq!(text[..bytes.end].chars().count(), end as usize);
            }
        }
    }
}
