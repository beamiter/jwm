//! Shared grammar for window and notification searches. Each picker
//! defines its own fields. Incomplete terms must leave no actionable row.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Term<'a, F> {
    pub(super) field: Option<F>,
    pub(super) value: &'a str,
    pub(super) excluded: bool,
    pub(super) quoted: bool,
}

// Preserve unknown prefixes, including URLs and times, as ordinary words.
fn field_prefix<'a, F>(
    input: &'a str,
    field_for: &impl Fn(&str) -> Option<F>,
) -> Option<(F, &'a str)> {
    let end = input.find(|c: char| c.is_whitespace() || matches!(c, ':' | '：'))?;
    let rest = input[end..].strip_prefix([':', '：'])?;
    Some((field_for(&input[..end])?, rest))
}

/// Values borrow the caller's normalized query. Quoting a whole term
/// protects a literal field name or leading minus.
pub(super) fn parse<F>(
    mut input: &str,
    field_for: impl Fn(&str) -> Option<F>,
) -> Option<Vec<Term<'_, F>>> {
    let mut terms = Vec::new();
    loop {
        input = input.trim_start();
        if input.is_empty() {
            return Some(terms);
        }
        let excluded = input.strip_prefix(['-', '－']);
        input = excluded.unwrap_or(input);
        let (field, remaining) = match field_prefix(input, &field_for) {
            Some((field, rest)) => (Some(field), rest),
            None => (None, input),
        };
        input = remaining;
        let mut chars = input.chars();
        let closing = match chars.next()? {
            '"' => Some('"'),
            '“' => Some('”'),
            _ => None,
        };
        let (value, rest) = if let Some(close) = closing {
            let (value, rest) = chars.as_str().split_once(close)?;
            if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                return None;
            }
            (value, rest)
        } else {
            input.split_at(input.find(char::is_whitespace).unwrap_or(input.len()))
        };
        if value.trim().is_empty() {
            return None;
        }
        terms.push(Term {
            field,
            value,
            excluded: excluded.is_some(),
            quoted: closing.is_some(),
        });
        input = rest;
    }
}
