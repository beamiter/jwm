//! Only a token boundary introduces syntax. Ctrl+-, ssh://host/a-b and
//! quotes inside a path stay intact.
use super::Shortcut;
use std::borrow::Cow;

pub(super) struct Word<'a> {
    pub text: &'a str,
    // Phrases, exclusions and complete chords use literal text and can also
    // spell a canonical shortcut, e.g. Ctrl+Enter for Control+Return.
    pub literal: Option<Shortcut>,
}

impl Word<'_> {
    pub fn matches_shortcut(&self, shortcut: Option<&str>) -> bool {
        let (Some(wanted), Some(label)) = (&self.literal, shortcut) else {
            return false;
        };
        wanted.matches_literal(label, self.text)
    }
}

// Keep the usual single word on the stack.
pub(super) enum Terms<'a> {
    Single(Word<'a>),
    Multiple {
        words: Vec<Word<'a>>,
        excluded: Vec<Word<'a>>,
    },
}

fn split(input: &str) -> Option<(&str, bool, &str)> {
    let mut chars = input.chars();
    let close = match chars.next()? {
        '"' => Some('"'),
        '“' => Some('”'),
        '＂' => Some('＂'),
        '”' => return None,
        _ => None,
    };
    let (text, rest) = if let Some(close) = close {
        let (text, rest) = chars.as_str().split_once(close)?;
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return None;
        }
        (text, rest)
    } else {
        input.split_at(input.find(char::is_whitespace).unwrap_or(input.len()))
    };
    if text.trim().is_empty() {
        return None;
    }
    Some((text, close.is_some(), rest.trim_start()))
}

impl<'a> Terms<'a> {
    pub fn parse(mut input: &'a str, filtered: bool) -> Option<Self> {
        let mut words = Vec::new();
        let mut excluded = Vec::new();
        while !input.is_empty() {
            let minus = input.strip_prefix(['-', '－']);
            let (text, quoted, rest) = split(minus.unwrap_or(input))?;
            // Reject a second filter, but allow its spelling inside a quote.
            if !quoted {
                if (filtered || minus.is_some()) && Shortcut::filter_value(text).is_some() {
                    return None;
                }
                if minus.is_some() && text.starts_with(['-', '－']) {
                    return None;
                }
            }
            let word = Word {
                text,
                literal: if quoted || minus.is_some() {
                    Some(Shortcut::literal(text))
                } else {
                    Shortcut::chord(text)
                },
            };
            if minus.is_some() {
                excluded.push(word);
            } else if rest.is_empty() && words.is_empty() && excluded.is_empty() {
                return Some(Self::Single(word));
            } else {
                words.push(word);
            }
            input = rest;
        }
        Some(Self::Multiple { words, excluded })
    }

    pub fn parts(&self) -> (&[Word<'a>], &[Word<'a>]) {
        match self {
            Self::Single(word) => (std::slice::from_ref(word), &[]),
            Self::Multiple { words, excluded } => (words, excluded),
        }
    }

    // Preserve spacing for ordinary title/alias ranking. Exclusions must
    // not affect which positive shortcut or title counts as exact.
    pub fn positive_text(&self, raw: &'a str) -> Cow<'a, str> {
        let (words, excluded) = self.parts();
        match words {
            [] => "".into(),
            [word] => word.text.into(),
            _ if excluded.is_empty() && !words.iter().any(|w| w.literal.is_some()) => raw.into(),
            _ => {
                let mut text = String::with_capacity(raw.len());
                for word in words {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(word.text);
                }
                text.into()
            }
        }
    }
}
