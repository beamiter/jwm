//! Match the same English stems used by SQLite's Porter index to source bytes.

use crate::{Result, question_scoring};
use jwm_file_core::Cancellation;
use rusqlite::{Connection, ffi};
use std::{
    collections::BTreeMap,
    ffi::{c_char, c_int, c_void},
    ops::Range,
    ptr, slice,
};

/// Return original UTF-8 token ranges whose stems match a question term.
/// Call on a worker using the verified source text, rather than derived snippets.
pub fn english_question_matches(
    text: &str,
    terms: &[String],
    cancel: &Cancellation,
) -> Result<Vec<Range<usize>>> {
    cancel.check()?;
    let db = Connection::open_in_memory()?;
    let matcher = EnglishMatcher::new(&db, terms, cancel)?;
    let mut ranges = Vec::new();
    matcher.tokenize(
        text,
        ffi::FTS5_TOKENIZE_DOCUMENT,
        &mut TokenContext {
            output: Output::Ranges(&matcher.stems, &mut ranges),
            cancel,
        },
    )?;
    if ranges.iter().any(|range| text.get(range.clone()).is_none()) {
        return Err("Invalid English token range".into());
    }
    Ok(ranges)
}

/// An original source token and the first query term with the same stem.
#[derive(Debug)]
pub struct EnglishQuestionMatch {
    pub range: Range<usize>,
    pub term: usize,
}

/// Match source bytes while retaining distinct query-stem identities for evidence scoring.
pub fn english_question_evidence(
    text: &str,
    terms: &[String],
    cancel: &Cancellation,
) -> Result<Vec<EnglishQuestionMatch>> {
    cancel.check()?;
    let db = Connection::open_in_memory()?;
    let matcher = EnglishMatcher::new(&db, terms, cancel)?;
    matcher.evidence(text, cancel)
}

/// Match several independent source texts with one query tokenizer. Each
/// result retains byte offsets local to its corresponding input text; page
/// boundaries never combine tokens. Cancellation returns no partial batch.
pub fn english_question_evidence_batch(
    texts: &[&str],
    terms: &[String],
    cancel: &Cancellation,
) -> Result<Vec<Vec<EnglishQuestionMatch>>> {
    cancel.check()?;
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let db = Connection::open_in_memory()?;
    let matcher = EnglishMatcher::new(&db, terms, cancel)?;
    texts
        .iter()
        .map(|text| matcher.evidence(text, cancel))
        .collect()
}

pub(super) struct EnglishMatcher<'a> {
    // SQLite owns the tokenizer definition until this connection is destroyed.
    _db: &'a Connection,
    methods: ffi::fts5_tokenizer,
    tokenizer: *mut ffi::Fts5Tokenizer,
    stems: BTreeMap<Vec<u8>, usize>,
}

impl<'a> EnglishMatcher<'a> {
    pub fn new(db: &'a Connection, terms: &[String], cancel: &Cancellation) -> Result<Self> {
        cancel.check()?;
        let api = question_scoring::fts_api(db)?;
        let mut methods = ffi::fts5_tokenizer {
            xCreate: None,
            xDelete: None,
            xTokenize: None,
        };
        let mut context = ptr::null_mut();
        // SAFETY: SQLite initializes both output parameters. The definition is
        // held by `db`, which remains borrowed for this matcher's lifetime.
        let find = unsafe { (*api).xFindTokenizer }.ok_or("SQLite tokenizer API unavailable")?;
        sqlite_ok(unsafe { find(api, c"porter".as_ptr(), &mut context, &mut methods) })?;
        let create = methods.xCreate.ok_or("English tokenizer unavailable")?;
        if methods.xDelete.is_none() || methods.xTokenize.is_none() {
            return Err("English tokenizer API unavailable".into());
        }
        let mut arguments = [
            c"unicode61".as_ptr(),
            c"remove_diacritics".as_ptr(),
            c"0".as_ptr(),
        ];
        let mut tokenizer = ptr::null_mut();
        // SAFETY: Arguments are static NUL-terminated strings. SQLite returns
        // an owned tokenizer instance, released by Drop using its own method.
        sqlite_ok(unsafe {
            create(
                context,
                arguments.as_mut_ptr(),
                arguments.len() as c_int,
                &mut tokenizer,
            )
        })?;
        if tokenizer.is_null() {
            return Err("English tokenizer unavailable".into());
        }
        let mut matcher = Self {
            _db: db,
            methods,
            tokenizer,
            stems: BTreeMap::new(),
        };
        let mut stems = BTreeMap::new();
        for (identity, term) in terms.iter().enumerate() {
            matcher.tokenize(
                term,
                ffi::FTS5_TOKENIZE_QUERY,
                &mut TokenContext {
                    output: Output::Stems(&mut stems, identity),
                    cancel,
                },
            )?;
        }
        matcher.stems = stems;
        Ok(matcher)
    }

    pub fn contains(&self, text: &str, cancel: &Cancellation) -> Result<bool> {
        let mut found = false;
        self.tokenize(
            text,
            ffi::FTS5_TOKENIZE_DOCUMENT,
            &mut TokenContext {
                output: Output::Any(&self.stems, &mut found),
                cancel,
            },
        )?;
        Ok(found)
    }

    fn evidence(&self, text: &str, cancel: &Cancellation) -> Result<Vec<EnglishQuestionMatch>> {
        let mut evidence = Vec::new();
        self.tokenize(
            text,
            ffi::FTS5_TOKENIZE_DOCUMENT,
            &mut TokenContext {
                output: Output::Evidence(&self.stems, &mut evidence),
                cancel,
            },
        )?;
        if evidence
            .iter()
            .any(|item| text.get(item.range.clone()).is_none())
        {
            return Err("Invalid English token range".into());
        }
        Ok(evidence)
    }

    fn tokenize(&self, text: &str, flags: c_int, context: &mut TokenContext<'_>) -> Result<()> {
        context.cancel.check()?;
        let length = c_int::try_from(text.len()).map_err(|_| "English source is too large")?;
        let tokenize = self
            .methods
            .xTokenize
            .ok_or("English tokenizer unavailable")?;
        // SAFETY: `text` and context remain alive during the synchronous call.
        // The callback receives the exact context type and never stores pointers.
        let code = unsafe {
            tokenize(
                self.tokenizer,
                ptr::from_mut(context).cast(),
                flags,
                text.as_ptr().cast(),
                length,
                Some(token),
            )
        };
        context.cancel.check()?;
        if code == ffi::SQLITE_DONE && matches!(&context.output,Output::Any(_,found) if **found) {
            return Ok(());
        }
        sqlite_ok(code)
    }
}

impl Drop for EnglishMatcher<'_> {
    fn drop(&mut self) {
        if let Some(delete) = self.methods.xDelete {
            // SAFETY: This instance was returned by the matching xCreate and
            // remains exclusively owned until this destructor runs.
            unsafe {
                delete(self.tokenizer);
            }
        }
    }
}

enum Output<'a> {
    Stems(&'a mut BTreeMap<Vec<u8>, usize>, usize),
    Ranges(&'a BTreeMap<Vec<u8>, usize>, &'a mut Vec<Range<usize>>),
    Evidence(
        &'a BTreeMap<Vec<u8>, usize>,
        &'a mut Vec<EnglishQuestionMatch>,
    ),
    Any(&'a BTreeMap<Vec<u8>, usize>, &'a mut bool),
}

struct TokenContext<'a> {
    output: Output<'a>,
    cancel: &'a Cancellation,
}

unsafe extern "C" fn token(
    context: *mut c_void,
    _flags: c_int,
    bytes: *const c_char,
    length: c_int,
    start: c_int,
    end: c_int,
) -> c_int {
    // SAFETY: tokenize() supplies a live TokenContext for this synchronous call.
    let Some(context) = (unsafe { context.cast::<TokenContext<'_>>().as_mut() }) else {
        return ffi::SQLITE_ERROR;
    };
    if context.cancel.check().is_err() {
        return ffi::SQLITE_INTERRUPT;
    }
    if bytes.is_null() || length < 0 || start < 0 || end < start {
        return ffi::SQLITE_CORRUPT;
    }
    // SAFETY: SQLite supplies this token buffer for the duration of the callback.
    let value = unsafe { slice::from_raw_parts(bytes.cast::<u8>(), length as usize) };
    match &mut context.output {
        Output::Stems(stems, identity) => {
            stems.entry(value.to_vec()).or_insert(*identity);
        }
        Output::Ranges(stems, ranges) if stems.contains_key(value) => {
            ranges.push(start as usize..end as usize);
        }
        Output::Evidence(stems, evidence) => {
            if let Some(term) = stems.get(value) {
                evidence.push(EnglishQuestionMatch {
                    range: start as usize..end as usize,
                    term: *term,
                });
            }
        }
        Output::Any(stems, found) if stems.contains_key(value) => {
            **found = true;
            return ffi::SQLITE_DONE;
        }
        _ => {}
    }
    ffi::SQLITE_OK
}

fn sqlite_ok(code: c_int) -> Result<()> {
    if code == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_preserves_single_text_evidence_and_independent_page_boundaries() {
        let terms = vec![
            "models".into(),
            "model".into(),
            "ring".into(),
            "training".into(),
            "f1".into(),
            "17".into(),
            "中文".into(),
        ];
        let texts = [
            "İstanbul models are trained.",
            "Rings, ringed, and ringside.",
            "",
            "F1: 17 中文",
            "mod",
            "els",
        ];
        let cancel = Cancellation::default();
        let batch = english_question_evidence_batch(&texts, &terms, &cancel).unwrap();
        assert_eq!(batch.len(), texts.len());
        for (text, actual) in texts.iter().zip(&batch) {
            let expected = english_question_evidence(text, &terms, &cancel).unwrap();
            let entries = |items: &[EnglishQuestionMatch]| {
                items
                    .iter()
                    .map(|item| (item.range.clone(), item.term))
                    .collect::<Vec<_>>()
            };
            assert_eq!(entries(actual), entries(&expected));
            assert!(
                actual
                    .iter()
                    .all(|item| text.get(item.range.clone()).is_some() && item.term < terms.len())
            );
        }
        assert_eq!(
            batch[0][0].term, 0,
            "duplicate Porter stems retain the first original term identity"
        );
        assert!(
            batch[4].is_empty() && batch[5].is_empty(),
            "independent page fragments cannot form a model token"
        );
        assert!(
            english_question_evidence_batch(&[], &terms, &cancel)
                .unwrap()
                .is_empty()
        );
        assert!(
            english_question_evidence_batch(&texts, &[], &cancel)
                .unwrap()
                .iter()
                .all(Vec::is_empty)
        );
        cancel.cancel();
        assert!(english_question_evidence_batch(&texts, &terms, &cancel).is_err());
        assert!(english_question_evidence_batch(&[], &terms, &cancel).is_err());
    }

    #[test]
    fn stems_keep_original_word_boundaries_and_unicode_byte_ranges() {
        let text =
            "İstanbul: studies of oscillating wings and oscillation. The winged alarm rings.";
        let terms = vec!["study".into(), "oscillations".into(), "wing".into()];
        let ranges = english_question_matches(text, &terms, &Cancellation::default()).unwrap();
        let matched = ranges
            .into_iter()
            .map(|range| &text[range])
            .collect::<Vec<_>>();
        assert_eq!(
            matched,
            ["studies", "oscillating", "wings", "oscillation", "winged"]
        );
        let evidence = english_question_evidence(text, &terms, &Cancellation::default()).unwrap();
        assert_eq!(
            evidence.iter().map(|item| item.term).collect::<Vec<_>>(),
            [0, 1, 2, 1, 2]
        );
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(english_question_matches(text, &terms, &cancel).is_err());
        assert!(
            english_question_matches(
                "Spring and ringside are different words.",
                &["ring".into()],
                &Cancellation::default()
            )
            .unwrap()
            .is_empty()
        );
    }
}
