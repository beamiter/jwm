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
