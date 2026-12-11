//! Dictionary-free Han tokenization for scored questions.

use rusqlite::{Connection, functions::FunctionFlags};

fn is_han(ch: char) -> bool {
    matches!(ch, '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{323af}')
}

pub fn cjk_question_terms(text: &str) -> Option<Vec<String>> {
    if !text.chars().any(is_han) {
        return None;
    }
    let folded = text.to_lowercase();
    let mut terms = Vec::new();
    tokenize(&folded, |term| {
        if !terms.iter().any(|existing| existing == term) {
            terms.push(term.to_owned());
        }
    });
    (!terms.is_empty()).then_some(terms)
}

pub(super) fn register(db: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_DETERMINISTIC | FunctionFlags::SQLITE_INNOCUOUS;
    db.create_scalar_function("jwm_cjk_tokens", 1, flags, |context| {
        let folded = context.get_raw(0).as_str()?;
        let mut out = String::new();
        tokenize(folded, |term| {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(term);
        });
        Ok(out)
    })
}

fn tokenize(text: &str, mut token: impl FnMut(&str)) {
    let mut start = 0;
    let mut current = None;
    for (at, ch) in text
        .char_indices()
        .chain(std::iter::once((text.len(), '\0')))
    {
        let next = if is_han(ch) {
            Some(true)
        } else if ch.is_alphanumeric() {
            Some(false)
        } else {
            None
        };
        if current == next {
            continue;
        }
        let span = &text[start..at];
        match current {
            Some(false) => token(span),
            Some(true) => {
                let mut indices = span.char_indices().peekable();
                while let Some((from, _)) = indices.next() {
                    if let Some(&(next, ch)) = indices.peek() {
                        token(&span[from..next + ch.len_utf8()]);
                    } else if from == 0 {
                        token(span);
                    }
                }
            }
            None => {}
        }
        start = at;
        current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_han_runs_and_alphanumeric_words() {
        assert_eq!(
            cjk_question_terms("T800支撑相，相与512Hz？甲").unwrap(),
            ["t800", "支撑", "撑相", "相与", "512hz", "甲"]
        );
        assert!(cjk_question_terms("When was T800 tested?").is_none());
    }
}
