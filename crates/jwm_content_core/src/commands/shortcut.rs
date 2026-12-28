//! Match shortcut labels, never change or install application accelerators.
use std::{borrow::Cow, cell::OnceCell};

const MODIFIERS: [&str; 6] = ["Ctrl", "Shift", "Alt", "Super", "Meta", "Hyper"];

fn modifier(label: &str) -> Option<u8> {
    let name = match label {
        s if s.eq_ignore_ascii_case("control") || s.eq_ignore_ascii_case("primary") => "Ctrl",
        s if s.eq_ignore_ascii_case("win") || s.eq_ignore_ascii_case("mod4") => "Super",
        s if s.eq_ignore_ascii_case("mod1") => "Alt",
        _ => label,
    };
    MODIFIERS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(name))
        .map(|i| 1 << i)
}

/// GTK can print Shift+Ctrl+I while the shortcuts view uses Ctrl+Shift+I.
/// Leave the final key intact, including a literal '+'.
fn parts(mut label: &str) -> (u8, &str) {
    let mut mask = 0;
    while let Some((head, rest)) = label.split_once('+')
        && let Some(bit) = modifier(head.trim())
    {
        if mask & bit != 0 {
            break;
        }
        mask |= bit;
        label = rest;
    }
    (mask, label.trim())
}

/// A consistent label for GTK accelerators in Files and Knowledge.
pub fn shortcut_label(label: &str) -> String {
    let (mask, key) = parts(label);
    let mut result = String::new();
    for (i, name) in MODIFIERS.iter().enumerate() {
        if mask & (1 << i) != 0 {
            result.push_str(name);
            result.push('+');
        }
    }
    result.push_str(if key.eq_ignore_ascii_case("return") {
        "Enter"
    } else {
        key
    });
    result
}

// Only normalize width in a shortcut, never a title, filename or keyword.
fn narrow(label: &str) -> Cow<'_, str> {
    if label.is_ascii() {
        return Cow::Borrowed(label);
    }
    Cow::Owned(
        label
            .chars()
            .map(|c| match c {
                '！'..='～' => char::from_u32(c as u32 - 0xfee0).unwrap(),
                _ => c,
            })
            .collect(),
    )
}

fn key_name(key: &str) -> &str {
    match key {
        "回车" => "Enter",
        "空格" => "Space",
        "删除" => "Delete",
        s if s.eq_ignore_ascii_case("return") => "Enter",
        s if s.eq_ignore_ascii_case("del") => "Delete",
        s if s.eq_ignore_ascii_case("esc") => "Escape",
        other => other,
    }
}

/// One candidate's displayed label. Filters and query terms share its parsed
/// modifiers and key without changing literal searches of the original text.
pub(super) struct ShortcutLabel<'a> {
    pub(super) raw: Option<&'a str>,
    parsed: OnceCell<(u8, &'a str)>,
}

impl<'a> ShortcutLabel<'a> {
    pub(super) fn new(raw: Option<&'a str>) -> Self {
        Self {
            raw,
            parsed: OnceCell::new(),
        }
    }

    fn parts(&self) -> Option<(u8, &'a str)> {
        let raw = self.raw?;
        Some(*self.parsed.get_or_init(|| {
            let (mask, key) = parts(raw);
            (mask, key_name(key))
        }))
    }
}

/// An unqualified shortcut is a ranking hint. A leading key: filter
/// restricts the catalog before scoring any remaining words.
pub(super) enum Shortcut {
    Prefer(u8, String),
    Require(u8, String),
    Modifiers(u8),
    Bound(bool),
}

impl Shortcut {
    pub(super) fn filter_value(input: &str) -> Option<&str> {
        match input.split_once([':', '：']) {
            Some(("key" | "快捷键", rest)) => Some(rest),
            _ => None,
        }
    }

    pub(super) fn filter(rest: &str) -> Option<(Self, &str)> {
        let (label, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let text = text.trim_start();
        let label = narrow(label);
        match label.as_ref() {
            "any" | "有" => return Some((Self::Bound(true), text)),
            "none" | "无" => return Some((Self::Bound(false), text)),
            _ => {}
        }
        let (mask, suffix) = parts(&label);
        if suffix.is_empty() || (suffix != "+" && suffix.contains('+')) {
            return None;
        }
        let selector = match modifier(suffix) {
            // "key:Ctrl +Enter" is an unfinished chord, not a
            // modifier search with a keyword from the shortcut.
            Some(last) if mask & last != 0 || text.starts_with(['+', '＋']) => return None,
            Some(last) => Self::Modifiers(mask | last),
            None => Self::Require(mask, key_name(suffix).into()),
        };
        Some((selector, text))
    }

    pub(super) fn prefer(text: &str) -> Self {
        let label = narrow(text);
        let (mask, suffix) = parts(&label);
        Self::prefer_parts(mask, suffix)
    }

    fn prefer_parts(mask: u8, suffix: &str) -> Self {
        // A plain search like "删除" can refer to many actions. Only
        // translate it to the Delete key in an explicit shortcut.
        if mask == 0 && !suffix.eq_ignore_ascii_case("return") {
            Self::Prefer(mask, suffix.into())
        } else {
            Self::Prefer(mask, key_name(suffix).into())
        }
    }

    /// A complete modified key can be combined with ordinary query words.
    /// Keep incomplete chords and names such as C++ as ordinary text.
    pub(super) fn chord(text: &str) -> Option<Self> {
        if !text.contains(['+', '＋']) {
            return None;
        }
        let label = narrow(text);
        let (mask, key) = parts(&label);
        if mask == 0
            || key.is_empty()
            || modifier(key).is_some()
            || (key != "+" && key.contains('+'))
        {
            return None;
        }
        Some(Self::Require(mask, key_name(key).into()))
    }

    /// In a phrase or exclusion, Ctrl, Ctrl+ and Ctrl+Shift all describe
    /// modifiers. Ctrl+- and Ctrl++ already have their final key.
    pub(super) fn literal(text: &str) -> Self {
        let label = narrow(text);
        let (mask, key) = parts(&label);
        if let Some(last) = modifier(key)
            && mask & last == 0
        {
            Self::Modifiers(mask | last)
        } else if mask != 0 && key.is_empty() {
            Self::Modifiers(mask)
        } else if mask != 0 {
            Self::Require(mask, key_name(key).into())
        } else {
            Self::prefer_parts(mask, key)
        }
    }

    pub(super) fn matches_literal(&self, label: &ShortcutLabel<'_>, text: &str) -> bool {
        // Only plain text can be a substring. A chord such as Ctrl+S must
        // never match the first characters of Ctrl+Shift+S.
        match self {
            Self::Prefer(..) => {
                self.rank(label) == Some(true)
                    || label.raw.is_some_and(|raw| {
                        super::folded(raw, &mut [0; super::LABEL_BYTES]).contains(text)
                    })
            }
            _ => self.rank(label).is_some(),
        }
    }

    /// A standalone availability filter does not need a candidate cache.
    pub(super) fn filter_matches(&self, raw: Option<&str>) -> bool {
        match self {
            Self::Bound(required) => raw.is_some_and(|label| !label.trim().is_empty()) == *required,
            _ => self.rank(&ShortcutLabel::new(raw)).is_some(),
        }
    }

    /// None hides the item. True gives an unqualified exact match priority.
    pub(super) fn rank(&self, shortcut: &ShortcutLabel<'_>) -> Option<bool> {
        let exact = |wanted, name: &str| {
            shortcut
                .parts()
                .is_some_and(|(actual, key)| actual == wanted && key.eq_ignore_ascii_case(name))
        };
        match self {
            // A modified label necessarily contains '+'. A query with no
            // modifiers and no plus can compare the untouched label directly,
            // including Return/Enter aliases, without parsing or caching it.
            Self::Prefer(0, name) if !name.contains('+') => Some(
                shortcut
                    .raw
                    .is_some_and(|label| key_name(label.trim()).eq_ignore_ascii_case(name)),
            ),
            Self::Prefer(mask, name) => Some(exact(*mask, name)),
            Self::Require(mask, name) => exact(*mask, name).then_some(false),
            Self::Modifiers(mask) => (shortcut.parts()?.0 & mask == *mask).then_some(false),
            Self::Bound(required) => {
                let bound = shortcut.raw.is_some_and(|label| !label.trim().is_empty());
                (bound == *required).then_some(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_and_terms_reuse_the_candidate_label_and_keep_literal_spelling() {
        let label = ShortcutLabel::new(Some(" Control + Shift + Return "));
        assert!(label.parsed.get().is_none());
        assert_eq!(Shortcut::Bound(true).rank(&label), Some(false));
        assert!(
            label.parsed.get().is_none(),
            "availability needs no key parsing"
        );
        let (filter, _) = Shortcut::filter("ctrl").unwrap();
        assert_eq!(filter.rank(&label), Some(false));
        assert_eq!(label.parsed.get(), Some(&(3, "Enter")));
        for text in ["ctrl", "shift", "ctrl+shift+enter", "control+shift+return"] {
            assert!(
                Shortcut::literal(text).matches_literal(&label, text),
                "{text}"
            );
            assert_eq!(label.parsed.get(), Some(&(3, "Enter")));
        }
        assert!(Shortcut::literal("return").matches_literal(&label, "return"));
        assert!(!Shortcut::literal("ctrl+enter").matches_literal(&label, "ctrl+enter"));
        assert!(
            !Shortcut::literal("ctrl+shift+enter")
                .matches_literal(&ShortcutLabel::new(None), "ctrl+shift+enter")
        );
    }

    #[test]
    fn plain_keys_and_availability_keep_the_label_unparsed() {
        for (raw, query, expected) in [
            (Some(" Space "), "space", true),
            (Some(" Return "), "enter", true),
            (Some("Enter"), "return", true),
            (Some("回车"), "enter", true),
            (Some("Ctrl+Enter"), "enter", false),
            (Some("Ctrl++"), "track", false),
            (Some("C++"), "track", false),
            (None, "track", false),
        ] {
            let label = ShortcutLabel::new(raw);
            assert_eq!(Shortcut::prefer(query).rank(&label), Some(expected));
            assert!(label.parsed.get().is_none(), "{raw:?}, {query}");
            let bound = raw.is_some_and(|raw| !raw.trim().is_empty());
            assert_eq!(Shortcut::Bound(true).filter_matches(raw), bound);
            assert_eq!(Shortcut::Bound(false).filter_matches(raw), !bound);
        }
        for raw in ["Ctrl++", "C++", "+"] {
            let label = ShortcutLabel::new(Some(raw));
            assert_eq!(Shortcut::prefer(raw).rank(&label), Some(true));
            assert!(label.parsed.get().is_some());
        }
    }
}
