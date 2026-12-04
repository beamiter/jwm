use super::*;

const NOTES_ID: &str = "00000000000000000000000000000001";

struct DataDirectory(PathBuf);

impl DataDirectory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "jwm-knowledge-{}",
            crate::markdown::new_id().unwrap()
        )))
    }
}

impl Drop for DataDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn observation<'a>(relative_path: &'a Path, fingerprint: &'a [u8]) -> FileObservation<'a> {
    FileObservation {
        root_path: Path::new("/research"),
        root_identity: b"authorized root",
        relative_path,
        source_identity: b"verified file identity",
        version_fingerprint: fingerprint,
        notes_id: Some(NOTES_ID),
    }
}

#[test]
fn migrates_existing_text_captures_and_persists_pdf_page_captures() {
    use crate::pdf_anchors::{PdfPageSize, PdfPageText, PdfRect, PdfWordBox};

    let data = DataDirectory::new();
    let mut store = Store::at(&data.0).unwrap();
    let space = store.create_space("Research").unwrap();
    store
        .allow_root(space, Path::new("/research"), b"authorized root")
        .unwrap();
    let (text_id, version) = store
        .register_file(space, observation(Path::new("notes.md"), b"first"))
        .unwrap();
    let text = Excerpt {
        id: crate::markdown::new_id().unwrap(),
        version,
        anchor: TextAnchor::capture("Measured", 0..8).unwrap(),
        comment: "Recheck the measurement".into(),
    };
    store.capture(space, &text).unwrap();

    // Schema 1 had the same rows without a discriminator and stored only text.
    store
        .0
        .execute_batch(
            "DROP TRIGGER space_root_inserted; DROP TRIGGER space_root_removed;
                        ALTER TABLE spaces DROP COLUMN root_revision;
                        ALTER TABLE excerpts DROP COLUMN anchor_kind; PRAGMA user_version=1;",
        )
        .unwrap();
    drop(store);
    let mut store = Store::at(&data.0).unwrap();
    assert_eq!(
        store.excerpts(space, &text_id).unwrap(),
        std::slice::from_ref(&text)
    );
    assert!(store.pdf_excerpts(space, &text_id).unwrap().is_empty());

    let mut document = observation(Path::new("article.pdf"), b"article-v1");
    document.notes_id = None;
    let (pdf_id, pdf_version) = store.register_file(space, document).unwrap();
    let words = [PdfWordBox {
        range: 0..7,
        bounds: PdfRect::from_points(36.0, 40.0, 87.0, 53.0).unwrap(),
    }];
    let page = PdfPageText::new(
        1,
        Some("ii"),
        PdfPageSize::from_points(612.0, 792.0).unwrap(),
        "Finding",
        &words,
    )
    .unwrap();
    let mut pdf = PdfExcerpt {
        id: text.id.clone(),
        version: pdf_version,
        anchor: PdfAnchor::capture(&page, 0..7).unwrap(),
        comment: "Compare against experiment".into(),
    };
    assert!(matches!(
        store.capture_pdf(space, &pdf),
        Err(StoreError::RequestConflict)
    ));
    pdf.id = crate::markdown::new_id().unwrap();
    store.capture_pdf(space, &pdf).unwrap();
    store.capture_pdf(space, &pdf).unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    let saved = store.pdf_excerpts(space, &pdf_id).unwrap();
    assert_eq!(saved, [pdf]);
    assert_eq!(saved[0].anchor.page_index(), 1);
    assert_eq!(saved[0].anchor.display_label(), Some("ii"));
    assert!(store.excerpts(space, &pdf_id).unwrap().is_empty());
}

#[test]
fn revoking_and_reattaching_an_identical_root_changes_the_authorization_revision() {
    let data = DataDirectory::new();
    let path = Path::new("/research");
    let mut store = Store::at(&data.0).unwrap();
    let space = store.create_space("Research").unwrap();
    let other = store.create_space("Other space").unwrap();
    assert_eq!(store.root_authorization(space).unwrap(), (0, Vec::new()));

    store.allow_root(space, path, b"verified root").unwrap();
    let (version, roots) = store.root_authorization(space).unwrap();
    store.allow_root(space, path, b"verified root").unwrap();
    assert_eq!(
        store.root_authorization(space).unwrap(),
        (version, roots.clone())
    );

    store.revoke_root(space, path).unwrap();
    assert_eq!(
        store.root_authorization(space).unwrap(),
        (version + 1, Vec::new())
    );
    store.allow_root(space, path, b"verified root").unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    assert_eq!(
        store.root_authorization(space).unwrap(),
        (version + 2, roots)
    );
    assert_eq!(store.root_authorization(other).unwrap(), (0, Vec::new()));
}

#[test]
fn sqlite_reopen_preserves_raw_paths_memberships_and_original_capture() {
    let data = DataDirectory::new();
    let path = PathBuf::from(OsString::from_vec(b"experiments/results-\xff.md".to_vec()));
    let mut store = Store::at(&data.0).unwrap();
    let space = store.create_space(" Robotics ").unwrap();
    let other = store.create_space("Engineering").unwrap();
    assert_eq!(store.create_space("Robotics").unwrap(), space);
    let collection = store.create_collection(space, "Evidence").unwrap();
    let other_collection = store.create_collection(other, "Evidence").unwrap();
    let root = Path::new("/research");
    store.allow_root(space, root, b"authorized root").unwrap();
    store.allow_root(other, root, b"authorized root").unwrap();
    let (document, first) = store
        .register_file(space, observation(&path, b"first"))
        .unwrap();
    assert_eq!(document, NOTES_ID);
    assert_eq!(
        store
            .register_file(other, observation(&path, b"first"))
            .unwrap(),
        (document.clone(), first)
    );
    store
        .set_membership(space, collection, &document, true)
        .unwrap();
    assert!(
        store
            .set_membership(space, other_collection, &document, true)
            .is_err()
    );
    store
        .set_reading_state(space, &document, ReadingState::Organized)
        .unwrap();

    let excerpt = Excerpt {
        id: crate::markdown::new_id().unwrap(),
        version: first,
        anchor: TextAnchor::capture("接触约束 verified", 0..12).unwrap(),
        comment: "Review the control trial".into(),
    };
    store.capture(space, &excerpt).unwrap();
    let revised = store
        .register_document_version(space, &document, observation(&path, b"second"))
        .unwrap();
    assert_ne!(first, revised);
    drop(store);

    let mut store = Store::at(&data.0).unwrap();
    assert_eq!(
        store.documents(space, Some(collection)).unwrap()[0].path,
        root.join(&path)
    );
    assert_eq!(
        store.documents(space, None).unwrap()[0].state,
        ReadingState::Organized
    );
    assert_eq!(
        store.documents(other, None).unwrap()[0].state,
        ReadingState::Inbox
    );
    assert_eq!(store.version(first).unwrap().unwrap().fingerprint, b"first");
    assert_eq!(
        store.version(first).unwrap().unwrap().captured_path,
        root.join(&path)
    );
    store.revoke_root(space, root).unwrap();
    store.remove_document(space, &document).unwrap();
    assert!(store.documents(space, Some(collection)).unwrap().is_empty());
    assert!(store.roots(space).unwrap().is_empty());
    assert_eq!(store.roots(other).unwrap().len(), 1);
    store.capture(space, &excerpt).unwrap(); // Replaying the same request is harmless.
    assert_eq!(
        store.excerpts(space, &document).unwrap(),
        std::slice::from_ref(&excerpt)
    );
    assert!(store.excerpts(other, &document).unwrap().is_empty());
    assert!(matches!(
        store.capture(other, &excerpt),
        Err(StoreError::RequestConflict)
    ));
}

#[test]
fn conflicts_leave_existing_documents_and_permissions_intact() {
    let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
    let space = store.create_space("Research").unwrap();
    let root = Path::new("/research");
    let original = Path::new("original.md");
    assert!(matches!(
        store.register_file(space, observation(original, b"first")),
        Err(StoreError::RootNotAuthorized)
    ));
    store.allow_root(space, root, b"authorized root").unwrap();
    let another = store.create_space("Another space").unwrap();
    let unrelated = store.create_collection(another, "Unrelated").unwrap();
    assert!(
        store
            .register_file_in_collection(space, unrelated, observation(original, b"first"))
            .is_err()
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    let (document, first) = store
        .register_file(space, observation(original, b"first"))
        .unwrap();
    assert!(matches!(
        store.register_file(space, observation(Path::new("copy.md"), b"first")),
        Err(StoreError::NotesIdConflict)
    ));
    let mut replaced = observation(original, b"second");
    replaced.source_identity = b"replacement file";
    assert!(matches!(
        store.register_file(space, replaced),
        Err(StoreError::SourceChanged)
    ));
    assert!(matches!(
        store.register_file(space, observation(Path::new("a/../outside.md"), b"first")),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.documents(space, None).unwrap().len(), 1);
    assert_eq!(store.version(first).unwrap().unwrap().fingerprint, b"first");
    store.remove_document(space, &document).unwrap();
    assert!(
        store
            .register_document_version(space, &document, observation(original, b"second"))
            .is_err()
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    store
        .allow_root(space, root, b"new authorized root")
        .unwrap();
    assert!(matches!(
        store.register_file(space, observation(original, b"second")),
        Err(StoreError::RootNotAuthorized)
    ));
}

#[test]
fn opening_a_future_schema_does_not_replace_it() {
    let data = DataDirectory::new();
    let store = Store::at(&data.0).unwrap();
    store.create_space("Must survive").unwrap();
    store
        .0
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    drop(store);
    assert!(
        matches!(Store::at(&data.0), Err(StoreError::UnsupportedSchema(version)) if version == SCHEMA_VERSION + 1)
    );
    let connection = Connection::open(data.0.join("knowledge.sqlite")).unwrap();
    let name: String = connection
        .query_row("SELECT name FROM spaces", [], |row| row.get(0))
        .unwrap();
    assert_eq!(name, "Must survive");
}
