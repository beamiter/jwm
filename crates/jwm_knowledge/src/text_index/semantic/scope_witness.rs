//! Optional original abstract definitions within an explicitly supplied hit set.

use super::{
    AnswerPassage, Kind, SemanticEvidence, SemanticIndex, SemanticPart, SpaceId, Store, TextHit,
    TextIndexError, check_active, pdf_tables,
};
use jwm_file_core::Cancellation;
use std::{
    collections::HashSet,
    ops::Range,
    time::{Duration, Instant},
};

const MAX_HITS: usize = 24;
const MAX_PAGE_BYTES: usize = 16 * 1024;
const MAX_SCAN_BYTES: usize = 256 * 1024;
const MAX_ABSTRACT_BYTES: usize = 4096;
const MAX_DEFINITION_BYTES: usize = 480;
const INSPECTION_TIME: Duration = Duration::from_secs(2);

impl SemanticIndex<'_> {
    /// Return a scope witness, never an answer or an inferred document identity.
    /// Uniqueness covers the supplied hits only. A saturated hit window cannot
    /// establish even that bounded scope and declines this optional extension.
    pub(crate) fn scope_definition(
        &self,
        store: &Store,
        space: SpaceId,
        question: &str,
        hits: &[TextHit],
        cancel: &Cancellation,
    ) -> Result<Option<AnswerPassage>, TextIndexError> {
        check_active(cancel)?;
        let Some(topic) = topic(question) else {
            return Ok(None);
        };
        if hits.is_empty() || hits.len() >= MAX_HITS {
            return Ok(None);
        }
        let (authorization, _) = store.root_authorization(space)?;
        let began = Instant::now();
        let retired = || cancel.check().is_err() || began.elapsed() >= INSPECTION_TIME;
        let inspect = || -> Result<Option<AnswerPassage>, TextIndexError> {
            let mut seen = HashSet::new();
            let mut inspected = Vec::new();
            let mut selected = None;
            let mut used = 0;
            for hit in hits.iter().filter(|hit| hit.kind() == Kind::Pdf) {
                check_active(cancel)?;
                if began.elapsed() >= INSPECTION_TIME {
                    return Ok(None);
                }
                if !seen.insert(hit.path()) {
                    continue;
                }
                let source = match self.0.confirm(store, space, hit, cancel) {
                    Ok(source) => source,
                    Err(
                        error @ (TextIndexError::Cancelled | TextIndexError::RootNotAuthorized),
                    ) => return Err(error),
                    Err(_) => return Ok(None),
                };
                // Inspect the original first page, including competing documents.
                // Cached names or titles cannot establish a definition.
                let document = match pdf_tables::open(&source, &retired) {
                    Ok(document) => document,
                    Err(_) => {
                        check_active(cancel)?;
                        return Ok(None);
                    }
                };
                let page = match document.extract_page(1, &retired) {
                    Ok(page) => page,
                    Err(_) => {
                        check_active(cancel)?;
                        return Ok(None);
                    }
                };
                if document.verify().is_err() || page.text.len() > MAX_PAGE_BYTES {
                    return Ok(None);
                }
                used += page.text.len();
                if used > MAX_SCAN_BYTES {
                    return Ok(None);
                }
                inspected.push(hit);
                let range = match definition(&page.text, &topic) {
                    Definition::Absent => continue,
                    Definition::Ambiguous => return Ok(None),
                    Definition::Unique(range) => range,
                };
                if selected.is_some() {
                    return Ok(None);
                }
                let original = &page.text[range.clone()];
                let evidence = SemanticEvidence {
                    hit: hit.clone(),
                    part: SemanticPart::Pdf {
                        page: 1,
                        byte_range: range,
                    },
                };
                let (location, text) = match self.locate_evidence(store, space, &evidence, cancel) {
                    Ok(located) => located,
                    Err(
                        error @ (TextIndexError::Cancelled | TextIndexError::RootNotAuthorized),
                    ) => return Err(error),
                    Err(_) => return Ok(None),
                };
                if text != original {
                    return Ok(None);
                }
                selected = Some(AnswerPassage {
                    location,
                    text,
                    matched_terms: topic.split_whitespace().count(),
                });
            }
            // An unavailable or edited competitor must not disappear from the
            // uniqueness check while another document donates the witness.
            for hit in inspected {
                check_active(cancel)?;
                if began.elapsed() >= INSPECTION_TIME {
                    return Ok(None);
                }
                match self.0.confirm(store, space, hit, cancel) {
                    Ok(_) => {}
                    Err(
                        error @ (TextIndexError::Cancelled | TextIndexError::RootNotAuthorized),
                    ) => return Err(error),
                    Err(_) => return Ok(None),
                }
            }
            Ok(selected)
        };
        let result = inspect();
        check_active(cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        result
    }
}

fn topic(question: &str) -> Option<String> {
    if question.len() > 512 {
        return None;
    }
    let words = question
        .trim()
        .trim_end_matches(['?', '!', '.', '？', '！', '。'])
        .split_whitespace()
        .collect::<Vec<_>>();
    let mut demonstratives = words
        .iter()
        .enumerate()
        .filter(|(_, word)| word.eq_ignore_ascii_case("this") || word.eq_ignore_ascii_case("that"));
    let (at, _) = demonstratives.next()?;
    if demonstratives.next().is_some() {
        return None;
    }
    let tail = &words[at + 1..];
    if !(2..=5).contains(&tail.len())
        || tail.iter().any(|word| {
            word.chars().count() > 48
                || word
                    .split('-')
                    .any(|part| part.is_empty() || !part.chars().all(char::is_alphabetic))
        })
    {
        return None;
    }
    let topic = tail.join(" ").to_lowercase();
    (topic.len() <= 160).then_some(topic)
}

#[derive(Debug, Eq, PartialEq)]
enum Definition {
    Absent,
    Unique(Range<usize>),
    Ambiguous,
}

fn definition(text: &str, topic: &str) -> Definition {
    let mut offset = 0;
    let mut start = None;
    let mut end = None;
    for line in text.split_inclusive('\n') {
        if line
            .trim()
            .trim_end_matches(':')
            .eq_ignore_ascii_case("abstract")
        {
            if start.is_some() {
                return Definition::Ambiguous;
            }
            start = Some(offset + line.len());
        } else if start.is_some() && introduction(line) {
            end = Some(offset);
            break;
        }
        offset += line.len();
    }
    let Some(start) = start else {
        return Definition::Absent;
    };
    let Some(end) = end else {
        return Definition::Ambiguous;
    };
    if end <= start || end - start > MAX_ABSTRACT_BYTES {
        return Definition::Ambiguous;
    }
    let body = &text[start..end];
    let mut began = 0;
    let mut selected = None;
    for (at, stop) in body.char_indices() {
        if !matches!(stop, '.' | '?' | '!' | '。' | '？' | '！') {
            continue;
        }
        let finish = at + stop.len_utf8();
        if !body[finish..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
        {
            continue;
        }
        let raw = &body[began..finish];
        began = finish;
        let sentence = raw.trim();
        let folded = sentence
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let defines = ["we study ", "we define ", "we introduce ", "we present "]
            .iter()
            .any(|cue| folded.starts_with(cue))
            && (folded.contains(" as ")
                || folded.contains(" is ")
                || folded.contains("—the task of "));
        if !defines || !whole_phrase(&folded, topic) {
            continue;
        }
        if sentence.len() > MAX_DEFINITION_BYTES || selected.is_some() {
            return Definition::Ambiguous;
        }
        let first = start + finish - raw.trim_start().len();
        selected = Some(first..first + sentence.len());
    }
    let trailing = body[began..]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if whole_phrase(&trailing, topic) {
        return Definition::Ambiguous;
    }
    selected.map_or(Definition::Absent, Definition::Unique)
}

fn introduction(line: &str) -> bool {
    let line = line.trim();
    if line.eq_ignore_ascii_case("introduction") {
        return true;
    }
    let Some((number, label)) = line.split_once(char::is_whitespace) else {
        return false;
    };
    !number.is_empty()
        && number.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
        && number.chars().any(|ch| ch.is_ascii_digit())
        && label.trim().eq_ignore_ascii_case("introduction")
}

fn whole_phrase(text: &str, phrase: &str) -> bool {
    let boundary = |ch: char| {
        !ch.is_alphanumeric() && !matches!(ch, '-' | '‐' | '‑' | '\u{00ad}' | '_' | '\'' | '’')
    };
    text.match_indices(phrase).any(|(at, _)| {
        text[..at].chars().next_back().is_none_or(boundary)
            && text[at + phrase.len()..]
                .chars()
                .next()
                .is_none_or(boundary)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{markdown, text_workspace};
    use std::{fs, path::PathBuf};

    const QUESTION: &str = "How many participants were trying this communication game?";
    const DEFINITION: &str = "We study text completion as a communication game.";

    #[test]
    fn demonstrative_requires_one_complete_bounded_terminal_topic() {
        assert_eq!(topic(QUESTION).as_deref(), Some("communication game"));
        assert_eq!(
            topic("What is that human-machine communication game?").as_deref(),
            Some("human-machine communication game")
        );
        for question in [
            "How many participants were trying a communication game?",
            "What is this game?",
            "Compare this communication game and that guessing game.",
            "What is this communication game, in 2020?",
            "What is this communication game/version?",
            "What is this communication game with too many qualifying topic words?",
        ] {
            assert_eq!(topic(question), None, "{question}");
        }
        assert_eq!(
            topic("What is this communication game for children?").as_deref(),
            Some("communication game for children")
        );
    }

    #[test]
    fn abstract_definition_keeps_original_unicode_and_full_word_boundaries() {
        let sentence = "We study textual autocomplete—the task of predicting a full sentence from a partial\nsentence—as a human-machine communication game.";
        let page = format!("A paper\nAbstract\n{sentence}\n1 Introduction\nBackground.");
        let Definition::Unique(range) = definition(&page, "communication game") else {
            panic!("expected one definition")
        };
        assert_eq!(&page[range], sentence);
        assert!(!whole_phrase(
            "communication gameplay",
            "communication game"
        ));
        assert!(!whole_phrase(
            "telecommunication game",
            "communication game"
        ));
        assert!(!whole_phrase(
            "non-communication game",
            "communication game"
        ));
        assert!(!whole_phrase(
            "communication game-like",
            "communication game"
        ));
        assert!(whole_phrase("a communication game.", "communication game"));
        assert!(!whole_phrase(
            "a communication game.",
            "communication game for children"
        ));
        assert_eq!(
            definition(
                "Communication game\nAbstract\nWe collected 100 records.\nIntroduction\n",
                "communication game"
            ),
            Definition::Absent
        );
        assert_eq!(
            definition(
                "Abstract\nWe study completion as a communication game.\nWe define another task as a communication game.\nIntroduction\n",
                "communication game"
            ),
            Definition::Ambiguous
        );
        assert_eq!(
            definition(
                "Abstract\nWe study completion as a communication game.",
                "communication game"
            ),
            Definition::Ambiguous
        );
        assert_eq!(
            definition(
                "Abstract\nWe study completion as a communication game\nIntroduction\n",
                "communication game"
            ),
            Definition::Ambiguous
        );
        let large = format!(
            "Abstract\n{}\n{DEFINITION}\nIntroduction\n",
            "x".repeat(MAX_ABSTRACT_BYTES)
        );
        assert_eq!(
            definition(&large, "communication game"),
            Definition::Ambiguous
        );
    }

    struct Fixture {
        directory: PathBuf,
        store: Store,
        space: SpaceId,
        index: super::super::TextIndex,
        root: crate::store::Root,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = std::env::temp_dir()
                .join(format!("jwm-scope-witness-{}", markdown::new_id().unwrap()));
            let sources = directory.join("sources");
            fs::create_dir_all(&sources).unwrap();
            let mut store = Store::at(&directory.join("profile")).unwrap();
            let space = store.create_space("Scope witnesses").unwrap();
            text_workspace::attach_root(&mut store, space, &sources).unwrap();
            let root = store.roots(space).unwrap().remove(0);
            let index = super::super::TextIndex::at(&directory.join("index")).unwrap();
            Self {
                directory,
                store,
                space,
                index,
                root,
            }
        }
        fn put(&self, name: &str, definition: &str) {
            let lines = [
                "Scope paper",
                "Abstract",
                definition,
                "1 Introduction",
                "Original source evidence.",
            ];
            let mut stream = "BT /F1 10 Tf 40 740 Td 12 TL\n".to_owned();
            for line in lines {
                stream.push_str(&format!("({line}) Tj T*\n"));
            }
            stream.push_str("ET\n");
            let objects = [
                "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
                format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
            ];
            let mut pdf = b"%PDF-1.4\n".to_vec();
            let mut offsets = Vec::new();
            for (index, object) in objects.iter().enumerate() {
                offsets.push(pdf.len());
                pdf.extend_from_slice(
                    format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes(),
                );
            }
            let xref = pdf.len();
            pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
            for offset in offsets {
                pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
            }
            pdf.extend_from_slice(
                format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                    .as_bytes(),
            );
            fs::write(self.root.path.join(name), pdf).unwrap();
        }
        fn hits(&self) -> Vec<TextHit> {
            let cancel = Cancellation::default();
            self.index
                .rebuild(&self.store, self.space, &self.root, &cancel)
                .unwrap();
            self.index
                .search(&self.store, self.space, "", &cancel)
                .unwrap()
                .hits
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    #[test]
    fn native_witness_preserves_exact_location_and_declines_ambiguous_or_stale_scope() {
        let _guard = crate::text_index::INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        fixture.put("owner.pdf", DEFINITION);
        fixture.put("competitor.pdf", "We collected unrelated samples.");
        let hits = fixture.hits();
        let semantic = SemanticIndex::new(&fixture.index);
        let cancel = Cancellation::default();
        let witness = semantic
            .scope_definition(&fixture.store, fixture.space, QUESTION, &hits, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(witness.text, DEFINITION);
        assert_eq!(
            witness.location.relative_path(),
            std::path::Path::new("owner.pdf")
        );
        assert_eq!(
            semantic
                .read_located_evidence(&fixture.store, fixture.space, &witness.location, &cancel)
                .unwrap(),
            DEFINITION
        );
        let mut duplicate = hits.clone();
        duplicate.push(hits[0].clone());
        assert!(
            semantic
                .scope_definition(&fixture.store, fixture.space, QUESTION, &duplicate, &cancel)
                .unwrap()
                .is_some()
        );
        assert!(
            semantic
                .scope_definition(
                    &fixture.store,
                    fixture.space,
                    QUESTION,
                    &vec![hits[0].clone(); MAX_HITS],
                    &cancel
                )
                .unwrap()
                .is_none()
        );
        fixture.put("competitor.pdf", DEFINITION);
        assert!(
            semantic
                .scope_definition(&fixture.store, fixture.space, QUESTION, &hits, &cancel)
                .unwrap()
                .is_none()
        );
        let ambiguous = fixture.hits();
        assert!(
            semantic
                .scope_definition(&fixture.store, fixture.space, QUESTION, &ambiguous, &cancel)
                .unwrap()
                .is_none()
        );
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            semantic.scope_definition(
                &fixture.store,
                fixture.space,
                QUESTION,
                &ambiguous,
                &cancelled
            ),
            Err(TextIndexError::Cancelled)
        ));
        fixture
            .store
            .revoke_root(fixture.space, &fixture.root.path)
            .unwrap();
        assert!(matches!(
            semantic.scope_definition(&fixture.store, fixture.space, QUESTION, &ambiguous, &cancel),
            Err(TextIndexError::RootNotAuthorized)
        ));
    }

    #[test]
    fn native_witness_rejects_cached_text_drift_and_other_spaces() {
        let _guard = crate::text_index::INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        fixture.put("owner.pdf", DEFINITION);
        let mut hits = fixture.hits();
        let other = fixture.store.create_space("Unrelated space").unwrap();
        let semantic = SemanticIndex::new(&fixture.index);
        let cancel = Cancellation::default();
        hits[0].space = other;
        assert!(matches!(
            semantic.scope_definition(&fixture.store, fixture.space, QUESTION, &hits, &cancel),
            Err(TextIndexError::RootNotAuthorized)
        ));
        hits[0].space = fixture.space;
        let db = rusqlite::Connection::open(
            fixture
                .index
                .catalog_directory(&fixture.root)
                .join("content.sqlite"),
        )
        .unwrap();
        db.execute(
            "UPDATE research_pdf_pages SET plain=replace(plain,'completion','completiox')",
            [],
        )
        .unwrap();
        assert!(
            semantic
                .scope_definition(&fixture.store, fixture.space, QUESTION, &hits, &cancel)
                .unwrap()
                .is_none()
        );
    }
}
