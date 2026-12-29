fn write_track_label(
    label: &mut String,
    index: usize,
    title: Option<&str>,
    language: Option<&str>,
) {
    use std::fmt::Write as _;
    label.clear();
    match title {
        Some(title) => label.push_str(title),
        None => write!(label, "Track {}", index + 1).expect("writing to String cannot fail"),
    }
    if let Some(language) = language {
        label.push_str(" · ");
        label.push_str(language);
    }
}

#[cfg(test)] mod tests {
    #[test]
    fn refreshed_track_labels_match_original_format_across_changes() {
        let values = [
            None,
            Some(""),
            Some("中文"),
            Some(" · "),
            Some("a\n\0b"),
            Some("İΣ"),
            Some("English"),
            Some("❤️"),
        ];
        let mut label = String::new();
        for index in [0, 1, 9, 99, 999, i32::MAX as usize] {
            for title in values {
                for language in values {
                    let name = title
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Track {}", index + 1));
                    let expected = language
                        .map_or_else(|| name.clone(), |language| format!("{name} · {language}"));
                    super::write_track_label(&mut label, index, title, language);
                    assert_eq!(label, expected);
                }
            }
        }
        super::write_track_label(&mut label, 0, Some("a sufficiently long label"), Some("en"));
        let allocation = label.as_ptr();
        super::write_track_label(&mut label, 0, Some("a sufficiently long label"), Some("en"));
        assert_eq!(label.as_ptr(), allocation);
    }

}
