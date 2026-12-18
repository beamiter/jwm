use super::*;
use crate::{markdown, text_workspace};
use std::{fs, os::unix::ffi::OsStringExt, path::PathBuf};

struct Fixture {
    directory: PathBuf,
    store: Store,
    space: SpaceId,
    roots: Vec<Root>,
    index: TextIndex,
}

impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "jwm-semantic-capacity-{}",
            markdown::new_id().unwrap()
        ));
        let source = directory.join("sources");
        fs::create_dir_all(&source).unwrap();
        for number in 0..=SEARCH_RESULT_LIMIT {
            fs::write(
                source.join(format!("000-code-{number:03}.rs")),
                "newly supported implementation evidence\n",
            )
            .unwrap();
        }
        fs::write(source.join("001-log.log"), "newly supported log evidence\n").unwrap();
        fs::write(
            source.join("900-note.md"),
            "# Existing note\nOriginal research evidence.\n",
        )
        .unwrap();
        fs::write(
            source.join("999-paper.pdf"),
            include_bytes!("../../../../jwm_pdf/tests/fixtures/labeled.pdf"),
        )
        .unwrap();
        let mut store = Store::at(&directory.join("profile")).unwrap();
        let space = store.create_space("Semantic capacity").unwrap();
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        let roots = store.roots(space).unwrap();
        let index = TextIndex::at(&directory.join("index")).unwrap();
        index
            .rebuild(&store, space, &roots[0], &Cancellation::default())
            .unwrap();
        Self {
            directory,
            store,
            space,
            roots,
            index,
        }
    }

    fn paths(&self) -> Vec<PathBuf> {
        let db = cache::open(&self.index.0, self.space, false)
            .unwrap()
            .unwrap();
        let mut query = db
            .prepare("SELECT DISTINCT relative FROM chunks ORDER BY relative")
            .unwrap();
        query
            .query_map([], |row| {
                let bytes: Vec<u8> = row.get(0)?;
                Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[derive(Default)]
struct Provider {
    passages: usize,
    batches: Vec<Vec<String>>,
    fail: bool,
    cancel_during_embedding: bool,
}

impl EmbeddingProvider for Provider {
    fn model(&self) -> EmbeddingModel {
        EmbeddingModel::new("capacity fixture", "v1", 2).unwrap()
    }

    fn embed(
        &mut self,
        kind: EmbeddingInput,
        inputs: &[&str],
        cancel: &Cancellation,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        if self.fail {
            return Err(EmbeddingError::Unavailable("simulated interrupted build"));
        }
        if kind == EmbeddingInput::Passage {
            self.passages += inputs.len();
            self.batches
                .push(inputs.iter().map(|input| (*input).to_owned()).collect());
            if self.cancel_during_embedding {
                cancel.cancel();
            }
        }
        Ok(vec![vec![1., 0.]; inputs.len()])
    }
}

#[test]
fn retained_pdf_evidence_requires_the_original_canonical_text() {
    let _guard = crate::text_index::INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let semantic = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    let mut provider = Provider::default();
    semantic
        .rebuild(
            &fixture.store,
            fixture.space,
            &fixture.roots,
            &mut provider,
            &cancel,
        )
        .unwrap();
    let search = |provider: &mut Provider| {
        semantic
            .search(
                &fixture.store,
                fixture.space,
                HybridRequest {
                    query: "type:pdf unseen interpretation",
                    roots: &fixture.roots,
                    limit: 1,
                    provider: Some(provider),
                },
                &cancel,
            )
            .unwrap()
    };
    let before = search(&mut provider);
    assert!(matches!(before.status, SemanticStatus::Ready(_)));
    let wrong_kind = SemanticEvidence {
        hit: before.evidence[0].hit().clone(),
        part: SemanticPart::Text { byte_range: 0..5 },
    };
    assert!(matches!(
        semantic.read_evidence(&fixture.store, fixture.space, &wrong_kind, &cancel),
        Err(TextIndexError::HitExpired)
    ));
    let original = semantic
        .read_evidence(&fixture.store, fixture.space, &before.evidence[0], &cancel)
        .unwrap();
    assert!(original.contains("Café evidence"));
    let legacy = rusqlite::Connection::open(fixture.index.0.join("semantic-v1").join(format!(
        "{:016x}.sqlite",
        i64::from_le_bytes(fixture.space.cache_key())
    )))
    .unwrap();
    legacy.execute("DROP TABLE pdf_witnesses", []).unwrap();
    assert!(matches!(
        search(&mut provider).status,
        SemanticStatus::Ready(_)
    ));

    let pdf_path = &fixture.roots[0].path.join("999-paper.pdf");
    let pdf_bytes = fs::read(pdf_path).unwrap();
    fs::write(
        fixture.roots[0].path.join("900-note.md"),
        "New note edition.",
    )
    .unwrap();
    fixture
        .index
        .rebuild(&fixture.store, fixture.space, &fixture.roots[0], &cancel)
        .unwrap();
    let without_witness = search(&mut provider);
    assert_eq!(without_witness.status, SemanticStatus::NeedsIndex);
    assert!(without_witness.evidence.is_empty());
    semantic
        .rebuild(
            &fixture.store,
            fixture.space,
            &fixture.roots,
            &mut provider,
            &cancel,
        )
        .unwrap();
    fs::write(
        fixture.roots[0].path.join("900-note.md"),
        "Another note edition.",
    )
    .unwrap();
    fixture
        .index
        .rebuild(&fixture.store, fixture.space, &fixture.roots[0], &cancel)
        .unwrap();
    let retained = search(&mut provider);
    assert!(matches!(retained.status, SemanticStatus::Retained { .. }));
    assert_eq!(retained.evidence[0].part(), before.evidence[0].part());
    assert_eq!(
        semantic
            .read_evidence(
                &fixture.store,
                fixture.space,
                &retained.evidence[0],
                &cancel
            )
            .unwrap(),
        original,
    );

    // Simulate a new PDF extraction with different text and the exact same
    // source file. A file version check alone would admit the old vectors.
    let mut catalog = rusqlite::Connection::open(
        fixture
            .index
            .catalog_directory(&fixture.roots[0])
            .join("content.sqlite"),
    )
    .unwrap();
    let changed = catalog.transaction().unwrap();
    assert_eq!(
        changed
            .execute(
                "UPDATE research_pdf_pages SET plain=replace(plain,'evidence','evidencx')",
                []
            )
            .unwrap(),
        2
    );
    changed
        .execute("UPDATE roots SET generation=generation+1", [])
        .unwrap();
    changed.commit().unwrap();
    assert_eq!(fs::read(pdf_path).unwrap(), pdf_bytes);
    let stale = search(&mut provider);
    assert_eq!(stale.status, SemanticStatus::NeedsIndex);
    assert!(stale.evidence.is_empty());
}

#[test]
fn deeper_passages_cannot_displace_another_documents_opening() {
    let _guard = crate::text_index::INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let cancel = Cancellation::default();
    let journal = format!(
        "{}\nThe final distinctive deep passage.\n",
        "The service completes a regular background check.\n".repeat(2400),
    );
    fs::write(fixture.roots[0].path.join("900-note.md"), journal).unwrap();
    fs::write(
        fixture.roots[0].path.join("901-short.md"),
        "A separate document's opening passage.\n",
    )
    .unwrap();
    fixture
        .index
        .rebuild(&fixture.store, fixture.space, &fixture.roots[0], &cancel)
        .unwrap();
    let mut provider = Provider::default();
    let coverage = SemanticIndex::new(&fixture.index)
        .rebuild_with_capacity(
            &fixture.store,
            fixture.space,
            &fixture.roots,
            &mut provider,
            &cancel,
            RebuildCapacity {
                documents: 2,
                chunks: MAX_DOCUMENT_CHUNKS + 1,
            },
        )
        .unwrap();
    assert_eq!(coverage.embedded_documents, 2);
    assert_eq!(coverage.chunks, MAX_DOCUMENT_CHUNKS + 1);
    assert!(coverage.partial);
    assert!(
        provider
            .batches
            .iter()
            .flatten()
            .any(|text| text.contains("separate document"))
    );
    assert!(
        !provider
            .batches
            .iter()
            .flatten()
            .any(|text| text.contains("final distinctive"))
    );
}

#[test]
fn added_source_types_cannot_evict_notes_and_pdfs_at_document_or_chunk_capacity() {
    let _guard = crate::text_index::INDEX_TEST.lock().unwrap();
    let fixture = Fixture::new();
    let index = SemanticIndex::new(&fixture.index);
    let cancel = Cancellation::default();
    for (run, capacity) in [
        RebuildCapacity {
            documents: 2,
            chunks: 10,
        },
        RebuildCapacity {
            documents: 10,
            chunks: 3,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let mut provider = Provider::default();
        let coverage = index
            .rebuild_with_capacity(
                &fixture.store,
                fixture.space,
                &fixture.roots,
                &mut provider,
                &cancel,
                capacity,
            )
            .unwrap();
        assert_eq!(coverage.embedded_documents, 2);
        assert!(coverage.partial);
        if run == 0 {
            assert_eq!(provider.batches.len(), 1);
            assert_eq!(provider.batches[0].len(), coverage.chunks);
            assert!(
                provider.batches[0]
                    .iter()
                    .any(|text| text.contains("Original research evidence")),
                "first publication embeds the note and PDF pages"
            );
        } else {
            assert!(
                provider.batches.is_empty(),
                "unchanged note and witness-verified PDF pages reuse cached vectors"
            );
        }
        assert_eq!(
            fixture.paths(),
            [PathBuf::from("900-note.md"), PathBuf::from("999-paper.pdf")]
        );
        for (kind, expected) in [("note", "900-note.md"), ("pdf", "999-paper.pdf")] {
            let result = index
                .search(
                    &fixture.store,
                    fixture.space,
                    HybridRequest {
                        query: &format!("type:{kind} semantically unrelated query"),
                        roots: &fixture.roots,
                        limit: 1,
                        provider: Some(&mut provider),
                    },
                    &cancel,
                )
                .unwrap();
            assert_eq!(
                result.page.search.hits[0].relative_path(),
                Path::new(expected)
            );
            assert!(
                !index
                    .read_evidence(&fixture.store, fixture.space, &result.evidence[0], &cancel,)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    let mut provider = Provider::default();
    let coverage = index
        .rebuild(
            &fixture.store,
            fixture.space,
            &fixture.roots,
            &mut provider,
            &cancel,
        )
        .unwrap();
    assert_eq!(coverage.embedded_documents, SEARCH_RESULT_LIMIT + 4);
    assert!(!coverage.partial);
    // Note + 2 witness-verified PDF pages were already embedded in the previous publication.
    assert_eq!(provider.passages, coverage.chunks - 3);
    assert_eq!(
        provider.batches.len(),
        provider.passages.div_ceil(EMBEDDING_BATCH)
    );
    assert!(
        provider
            .batches
            .iter()
            .all(|batch| batch.len() <= EMBEDDING_BATCH)
    );
    assert_eq!(provider.batches[0].len(), EMBEDDING_BATCH);
    assert!(
        provider.batches[0]
            .iter()
            .any(|text| text.contains("implementation evidence"))
    );
    let paths = fixture.paths();
    let before = provider.passages;
    let batches = provider.batches.len();
    index
        .rebuild(
            &fixture.store,
            fixture.space,
            &fixture.roots,
            &mut provider,
            &cancel,
        )
        .unwrap();
    assert_eq!(
        provider.passages - before,
        0,
        "unchanged sources and witness-verified PDF pages require zero re-embedding"
    );
    assert_eq!(provider.batches.len() - batches, 0);

    // Mutating canonical PDF text without changing the PDF file bytes must
    // invalidate the SHA-256 witness and trigger re-embedding for both pages.
    let mut catalog = rusqlite::Connection::open(
        fixture
            .index
            .catalog_directory(&fixture.roots[0])
            .join("content.sqlite"),
    )
    .unwrap();
    let changed = catalog.transaction().unwrap();
    assert_eq!(
        changed
            .execute(
                "UPDATE research_pdf_pages SET plain=replace(plain,'evidence','evidencx')",
                []
            )
            .unwrap(),
        2
    );
    changed
        .execute("UPDATE roots SET generation=generation+1", [])
        .unwrap();
    changed.commit().unwrap();
    index
        .rebuild(
            &fixture.store,
            fixture.space,
            &fixture.roots,
            &mut provider,
            &cancel,
        )
        .unwrap();
    assert_eq!(
        provider.passages - before,
        2,
        "changed PDF extracted text invalidates witnesses and re-embeds both pages"
    );
    fs::write(
        fixture.roots[0].path.join("900-note.md"),
        "# Updated note\nModified evidence requiring fresh embeddings.\n",
    )
    .unwrap();
    fixture
        .index
        .rebuild(&fixture.store, fixture.space, &fixture.roots[0], &cancel)
        .unwrap();
    provider.fail = true;
    assert!(
        index
            .rebuild(
                &fixture.store,
                fixture.space,
                &fixture.roots,
                &mut provider,
                &cancel
            )
            .is_err()
    );
    assert_eq!(
        fixture.paths(),
        paths,
        "failed builds preserve the previous complete publication"
    );
    provider.fail = false;
    provider.cancel_during_embedding = true;
    assert!(
        index
            .rebuild(
                &fixture.store,
                fixture.space,
                &fixture.roots,
                &mut provider,
                &Cancellation::default(),
            )
            .is_err()
    );
    assert_eq!(
        fixture.paths(),
        paths,
        "cancelled batches preserve the previous publication"
    );
}

#[test]
fn structure_aware_chunking_prefers_headings_and_preserves_exact_byte_offsets() {
    let intro = "Alpha ".repeat(140); // ~840 bytes (in [60%, 100%] of CHUNK_BYTES=1200)
    let section_two = "# Section Two\n\nSecond paragraph with complete sentences. ".repeat(15);
    let content = format!("# Section One\n\n{intro}\n{section_two}");
    let mut passages = Vec::new();
    collect_passages(&mut passages, 0, &content);
    assert!(passages.len() >= 2);
    // First chunk should break cleanly right before `# Section Two` rather than mid-heading.
    assert!(!passages[0].text.contains("# Section Two"));
    assert!(passages[1].text.contains("# Section Two"));
    // Every passage range must map verbatim back to the exact slice of `content`.
    for passage in &passages {
        assert_eq!(&content[passage.range.clone()], passage.text);
    }
}
