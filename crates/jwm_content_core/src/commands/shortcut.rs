//! Match shortcut labels, never change or install application accelerators.
use std::borrow::Cow;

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

/// An unqualified shortcut is a ranking hint. A leading key: filter
/// restricts the catalog before scoring any remaining words.
pub(super) enum Shortcut {
    Prefer(u8, String),
    Require(u8, String),
    Modifiers(u8),
    Bound(bool),
}

impl Shortcut {
    pub(super) fn parse(query: &str) -> Option<(Self, &str)> {
        let filter = match query.split_once([':', '：']) {
            Some(("key" | "快捷键", rest)) => Some(rest),
            _ => None,
        };
        let (label, text) = match filter {
            Some(rest) => rest.split_once(char::is_whitespace).unwrap_or((rest, "")),
            None => (query, query),
        };
        let text = text.trim_start();
        let label = narrow(label);
        if filter.is_some() {
            // A second filter is ambiguous. Never fall through to a title
            // that happens to contain it, such as a bookmark called "key:none".
            if text
                .split_whitespace()
                .any(|word| matches!(word.split_once([':', '：']), Some(("key" | "快捷键", _))))
            {
                return None;
            }
            match label.as_ref() {
                "any" | "有" => return Some((Self::Bound(true), text)),
                "none" | "无" => return Some((Self::Bound(false), text)),
                _ => {}
            }
        }
        let (mask, suffix) = parts(&label);
        let shortcut = match filter {
            // A plain search like "删除" can refer to many actions. Only
            // translate it to the Delete key in an explicit shortcut.
            None if mask == 0 && !suffix.eq_ignore_ascii_case("return") => {
                Self::Prefer(mask, suffix.into())
            }
            None => Self::Prefer(mask, key_name(suffix).into()),
            Some(_) if suffix.is_empty() || (suffix != "+" && suffix.contains('+')) => return None,
            Some(_) => match modifier(suffix) {
                // "key:Ctrl +Enter" is an unfinished chord, not a
                // modifier search with a keyword from the shortcut.
                Some(last) if mask & last != 0 || text.starts_with(['+', '＋']) => return None,
                Some(last) => Self::Modifiers(mask | last),
                None => Self::Require(mask, key_name(suffix).into()),
            },
        };
        Some((shortcut, text))
    }

    /// None hides the item. True gives an unqualified exact match priority.
    pub(super) fn rank(&self, shortcut: Option<&str>) -> Option<bool> {
        let exact = |label: &str, wanted, name: &str| {
            let (actual, key) = parts(label);
            actual == wanted && key_name(key).eq_ignore_ascii_case(name)
        };
        match self {
            Self::Prefer(mask, name) => {
                Some(shortcut.is_some_and(|label| exact(label, *mask, name)))
            }
            Self::Require(mask, name) => exact(shortcut?, *mask, name).then_some(false),
            Self::Modifiers(mask) => (parts(shortcut?).0 & mask == *mask).then_some(false),
            Self::Bound(required) => {
                let bound = shortcut.is_some_and(|label| !label.trim().is_empty());
                (bound == *required).then_some(false)
            }
        }
    }
}
