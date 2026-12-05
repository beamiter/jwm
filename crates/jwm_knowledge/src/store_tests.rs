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

#[cfg(not(feature = "web-links"))]
#[test]
fn local_profiles_keep_web_link_schema_and_exports_without_url_parsing() {
    let data = DataDirectory::new();
    let store = Store::at(&data.0).unwrap();
    let space = store.create_space("Research").unwrap();
    store
        .0
        .execute_batch("DROP TABLE web_links; PRAGMA user_version=10;")
        .unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    let url = "https://example.test/guide#citation";
    store
        .0
        .execute(
            "INSERT INTO web_links(space_id, url, description) VALUES (?, ?, ?)",
            params![space.0, url, "Saved citation"],
        )
        .unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    let backup = data.0.join("links-backup");
    store
        .export_bundle(&backup, false, &jwm_file_core::Cancellation::default())
        .unwrap();
    let manifest = fs::read_to_string(backup.join("records.jsonl")).unwrap();
    assert!(manifest.lines().any(|entry| {
        let entry: serde_json::Value = serde_json::from_str(entry).unwrap();
        entry["record"] == "web_link"
            && entry["space_id"] == space.0
            && entry["url"] == url
            && entry["description"] == "Saved citation"
    }));
}

#[cfg(feature = "web-links")]
#[test]
fn migrates_stores_and_exports_web_links_in_their_own_spaces() {
    let data = DataDirectory::new();
    let store = Store::at(&data.0).unwrap();
    let research = store.create_space("Research").unwrap();
    let private = store.create_space("Private").unwrap();
    store
        .create_collection(research, "Keep this collection")
        .unwrap();
    store
        .0
        .execute_batch("DROP TABLE web_links; PRAGMA user_version=10;")
        .unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    assert_eq!(store.collections(research).unwrap().len(), 1);
    assert!(store.web_links(research).unwrap().is_empty());
    let url = "https://example.test/results?sort=recent#section";
    let first = store
        .save_web_link(
            research,
            " HTTPS://EXAMPLE.TEST:443/results?sort=recent#section ",
            "",
        )
        .unwrap();
    assert_eq!(first.url(), url);
    let saved = store.save_web_link(research, url, "现场记录").unwrap();
    assert_eq!(saved.id, first.id);
    let secret = store
        .save_web_link(private, url, "Different context")
        .unwrap();
    assert_ne!(saved.id, secret.id);
    assert!(store.documents(research, None).unwrap().is_empty());
    drop(store);

    let store = Store::at(&data.0).unwrap();
    assert_eq!(
        store.web_links(research).unwrap(),
        std::slice::from_ref(&saved)
    );
    assert_eq!(
        store.web_links(private).unwrap(),
        std::slice::from_ref(&secret)
    );
    let backup = data.0.join("links-backup");
    let outcome = store
        .export_bundle(&backup, true, &jwm_file_core::Cancellation::default())
        .unwrap();
    assert_eq!(outcome.copied_sources, 0);
    let manifest = fs::read_to_string(backup.join("records.jsonl")).unwrap();
    let records = manifest
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|value| value["record"] == "web_link")
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["id"], saved.id);
    assert_eq!(records[0]["space_id"], research.0);
    assert_eq!(records[0]["url"], url);
    assert_eq!(records[0]["description"], "现场记录");
    assert_eq!(records[1]["id"], secret.id);
    assert_eq!(
        Store::at(&backup).unwrap().web_links(research).unwrap(),
        [saved]
    );
}

#[cfg(feature = "web-links")]
#[test]
fn web_links_require_an_explicit_web_authority_without_credentials_or_controls() {
    let store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
    let space = store.create_space("Links").unwrap();
    for rejected in [
        "https:/example.test",
        "https:///example.test",
        "https://",
        "https://?q=1",
        "file:///tmp/secret",
        "javascript:alert(1)",
        "ftp://example.test/",
        "https://@example.test/",
        "http://name:password@example.test/",
        "https://example.test\\@else.test",
        "https://invalid..test/",
        "https://./",
        "https://example.test:99999/",
        "https://example.test/?x=has a space",
        "https://example.test/?x=%0d%0a",
        "http://example.test/\n",
        "\thttp://example.test/",
        "https://example.test/?x=%7f",
    ] {
        assert!(
            store.save_web_link(space, rejected, "").is_err(),
            "{rejected:?}"
        );
    }
    assert!(
        store
            .save_web_link(space, "https://example.test/", "Invalid\0description")
            .is_err()
    );
    assert!(store.web_links(space).unwrap().is_empty());
    assert_eq!(
        store
            .save_web_link(space, "https://BÜCHER.example/guide", "")
            .unwrap()
            .url(),
        "https://xn--bcher-kva.example/guide"
    );
    assert_eq!(
        store
            .save_web_link(space, "http://[::1]:8080/path", "")
            .unwrap()
            .url(),
        "http://[::1]:8080/path"
    );
}

#[test]
fn migrates_and_exports_space_scoped_smart_collections() {
    let data = DataDirectory::new();
    let store = Store::at(&data.0).unwrap();
    let research = store.create_space("Research").unwrap();
    let development = store.create_space("Development").unwrap();
    store
        .0
        .execute_batch(
            "DROP TABLE smart_collections; DROP INDEX document_tags_exact_search;
             PRAGMA user_version=9;",
        )
        .unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    let name = "待验证";
    let query = "type:pdf status:unread \"接触约束\"";
    store
        .create_smart_collection(research, name, query)
        .unwrap();
    assert!(
        store
            .create_smart_collection(research, name, "other")
            .is_err()
    );
    store
        .create_smart_collection(development, name, "type:log")
        .unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    let saved = SmartCollection {
        name: name.into(),
        query: query.into(),
    };
    assert_eq!(
        store.smart_collections(research).unwrap(),
        std::slice::from_ref(&saved)
    );
    assert_ne!(
        store.smart_collections(development).unwrap(),
        std::slice::from_ref(&saved)
    );

    let destination = data.0.join("backup");
    store
        .export_bundle(&destination, false, &jwm_file_core::Cancellation::default())
        .unwrap();
    let manifest = fs::read_to_string(destination.join("records.jsonl")).unwrap();
    assert!(manifest.lines().any(|entry| {
        let entry: serde_json::Value = serde_json::from_str(entry).unwrap();
        entry["record"] == "smart_collection" && entry["query"] == query
    }));

    store.remove_smart_collection(research, &saved).unwrap();
    assert!(store.smart_collections(research).unwrap().is_empty());
    assert_eq!(store.smart_collections(development).unwrap().len(), 1);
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
            "DROP TABLE index_refresh_jobs;
                        DROP TRIGGER space_root_inserted; DROP TRIGGER space_root_removed;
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
    assert_eq!(
        store.locate_excerpt(&text.id).unwrap(),
        Some(LocatedExcerpt {
            space,
            document: text_id.clone(),
            path: PathBuf::from("/research/notes.md"),
            excerpt: SavedExcerpt::Text(text.clone()),
        })
    );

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

    // Schema 4 already stored PDF excerpts. Preserve both kinds when the
    // excerpt table is rebuilt, including its original insertion order.
    store
        .0
        .execute_batch(
            "DROP INDEX excerpts_space_version;
             ALTER TABLE excerpts RENAME TO new_excerpts;
             CREATE TABLE excerpts (
                 id TEXT PRIMARY KEY,
                 space_id INTEGER NOT NULL REFERENCES spaces(id),
                 version_id INTEGER NOT NULL REFERENCES versions(id),
                 anchor_json TEXT NOT NULL,
                 comment TEXT NOT NULL,
                 anchor_kind TEXT NOT NULL DEFAULT 'text'
                     CHECK (anchor_kind IN ('text', 'pdf-page'))
             ) STRICT;
             CREATE INDEX excerpts_space_version ON excerpts(space_id, version_id);
             INSERT INTO excerpts(rowid, id, space_id, version_id, anchor_json, comment, anchor_kind)
                 SELECT rowid * 3, id, space_id, version_id, anchor_json, comment, anchor_kind
                 FROM new_excerpts;
             DROP TABLE new_excerpts;
             PRAGMA user_version=4;",
        )
        .unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    assert_eq!(
        store.excerpts(space, &text_id).unwrap(),
        std::slice::from_ref(&text)
    );
    let rows = store
        .0
        .prepare("SELECT rowid, id FROM excerpts ORDER BY rowid")
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows, [(3, text.id), (6, pdf.id.clone())]);
    let saved = store.pdf_excerpts(space, &pdf_id).unwrap();
    assert_eq!(saved, std::slice::from_ref(&pdf));
    assert_eq!(saved[0].anchor.page_index(), 1);
    assert_eq!(saved[0].anchor.display_label(), Some("ii"));
    assert!(store.excerpts(space, &pdf_id).unwrap().is_empty());
    assert_eq!(
        store.locate_excerpt(&pdf.id).unwrap(),
        Some(LocatedExcerpt {
            space,
            document: pdf_id,
            path: PathBuf::from("/research/article.pdf"),
            excerpt: SavedExcerpt::Pdf(pdf.clone()),
        })
    );
}

#[cfg(all(feature = "image-reader", feature = "media-reader"))]
#[test]
fn schema_five_retains_existing_images_when_media_anchors_are_added() {
    use crate::{
        image_anchors::{ImageFrame, ImageSelection},
        media_anchors::{MediaSelection, MediaTimeline, MediaTracks},
    };

    let data = DataDirectory::new();
    let mut store = Store::at(&data.0).unwrap();
    let space = store.create_space("Mixed evidence").unwrap();
    store
        .allow_root(space, Path::new("/research"), b"authorized root")
        .unwrap();
    let (image_id, image_version) = store
        .register_file(
            space,
            FileObservation {
                relative_path: Path::new("image.png"),
                notes_id: None,
                ..observation(Path::new("image.png"), b"image")
            },
        )
        .unwrap();
    let image = ImageExcerpt {
        id: crate::markdown::new_id().unwrap(),
        version: image_version,
        anchor: ImageAnchor::capture(ImageFrame::new(12, 24).unwrap(), ImageSelection::Whole)
            .unwrap(),
        comment: "Existing source".into(),
    };
    store.capture_image(space, &image).unwrap();
    let old_schema = EXCERPTS_SCHEMA.replace(", 'media-time'", "");
    store.0.execute_batch(&format!(
        "DROP INDEX excerpts_space_version;
         ALTER TABLE excerpts RENAME TO new_excerpts;
         {old_schema}
         INSERT INTO excerpts(rowid, id, space_id, version_id, anchor_json, comment, anchor_kind)
             SELECT 19, id, space_id, version_id, anchor_json, comment, anchor_kind FROM new_excerpts;
         DROP TABLE new_excerpts;
         PRAGMA user_version=5;"
    )).unwrap();
    drop(store);

    let mut store = Store::at(&data.0).unwrap();
    assert_eq!(
        store.image_excerpts(space, &image_id).unwrap(),
        std::slice::from_ref(&image)
    );
    assert_eq!(
        store
            .0
            .query_row(
                "SELECT rowid FROM excerpts WHERE id=?",
                [&image.id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        19
    );
    let (media_id, media_version) = store
        .register_file(
            space,
            FileObservation {
                relative_path: Path::new("timeline.wav"),
                notes_id: None,
                ..observation(Path::new("timeline.wav"), b"media")
            },
        )
        .unwrap();
    let media = MediaExcerpt {
        id: crate::markdown::new_id().unwrap(),
        version: media_version,
        anchor: MediaAnchor::capture(
            MediaTimeline::new(100, 1, 0).unwrap(),
            MediaSelection::Point { at_ns: 2 },
            MediaTracks::default(),
        )
        .unwrap(),
        comment: "New time anchor".into(),
    };
    store.capture_media(space, &media).unwrap();
    assert_eq!(store.media_excerpts(space, &media_id).unwrap(), [media]);
}

#[cfg(feature = "text-index")]
#[test]
fn schema_three_retains_authorization_revisions_when_refresh_jobs_are_added() {
    let data = DataDirectory::new();
    let mut store = Store::at(&data.0).unwrap();
    let space = store.create_space("Research").unwrap();
    store
        .allow_root(space, Path::new("/research"), b"root")
        .unwrap();
    let before = store.root_authorization(space).unwrap();
    store
        .0
        .execute_batch("DROP TABLE index_refresh_jobs; PRAGMA user_version=3;")
        .unwrap();
    drop(store);

    let store = Store::at(&data.0).unwrap();
    assert_eq!(store.root_authorization(space).unwrap(), before);
    let job = store.request_index_refresh(space, &before.1[0]).unwrap();
    assert_eq!(store.pending_index_refreshes(space).unwrap(), [job]);
    store.revoke_root(space, Path::new("/research")).unwrap();
    assert_eq!(store.root_authorization(space).unwrap().0, before.0 + 1);
    assert!(store.pending_index_refreshes(space).unwrap().is_empty());
}

#[test]
fn locates_excerpts_in_the_exact_owning_membership_and_captured_version() {
    let mut store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
    let space = store.create_space("Research").unwrap();
    let other = store.create_space("Other research").unwrap();
    let root = Path::new("/research");
    for member in [space, other] {
        store.allow_root(member, root, b"authorized root").unwrap();
    }
    let source = Path::new("source.md");
    let (document, first) = store
        .register_file(space, observation(source, b"first"))
        .unwrap();
    let (_, second) = store
        .register_file(other, observation(source, b"second"))
        .unwrap();
    let first_excerpt = Excerpt {
        id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        version: first,
        anchor: TextAnchor::capture("Original text", 0..8).unwrap(),
        comment: "First review".into(),
    };
    let second_excerpt = Excerpt {
        id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        version: second,
        anchor: TextAnchor::capture("Revised text", 0..7).unwrap(),
        comment: "Another review".into(),
    };
    store.capture(space, &first_excerpt).unwrap();
    store.capture(other, &second_excerpt).unwrap();
    let current_path = b"/research/moved-\xff.md";
    store
        .0
        .execute(
            "UPDATE documents SET current_path=? WHERE id=?",
            params![current_path.as_slice(), document],
        )
        .unwrap();
    for (space, excerpt) in [(space, &first_excerpt), (other, &second_excerpt)] {
        assert_eq!(
            store.locate_excerpt(&excerpt.id).unwrap(),
            Some(LocatedExcerpt {
                space,
                document: document.clone(),
                path: decode_path(current_path.to_vec()),
                excerpt: SavedExcerpt::Text(excerpt.clone()),
            })
        );
        assert_eq!(
            store
                .version(excerpt.version)
                .unwrap()
                .unwrap()
                .captured_path,
            root.join(source)
        );
    }

    store.remove_document(space, &document).unwrap();
    assert!(store.locate_excerpt(&first_excerpt.id).unwrap().is_none());
    assert_eq!(
        store
            .locate_excerpt(&second_excerpt.id)
            .unwrap()
            .unwrap()
            .space,
        other
    );
    assert!(matches!(
        store.locate_excerpt("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        Err(StoreError::Invalid(_))
    ));
    assert!(
        store
            .locate_excerpt("cccccccccccccccccccccccccccccccc")
            .unwrap()
            .is_none()
    );

    store
        .0
        .execute(
            "UPDATE excerpts SET anchor_kind='pdf-page' WHERE id=?",
            [&second_excerpt.id],
        )
        .unwrap();
    assert!(matches!(
        store.locate_excerpt(&second_excerpt.id),
        Err(StoreError::Anchor(_))
    ));
    store
        .0
        .execute(
            "UPDATE excerpts SET anchor_kind='text', anchor_json=? WHERE id=?",
            params![
                r#"{"range":{"start":0,"end":9},"quote":"short","prefix":"","suffix":""}"#,
                second_excerpt.id
            ],
        )
        .unwrap();
    assert!(matches!(
        store.locate_excerpt(&second_excerpt.id),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn excerpt_deletion_requires_the_current_membership_and_exact_captured_version() {
    let data = DataDirectory::new();
    let mut store = Store::at(&data.0).unwrap();
    let space = store.create_space("Research").unwrap();
    let other = store.create_space("Other project").unwrap();
    for owner in [space, other] {
        store
            .allow_root(owner, Path::new("/research"), b"authorized root")
            .unwrap();
    }
    let source = Path::new("source.md");
    let (document, captured) = store
        .register_file(space, observation(source, b"captured"))
        .unwrap();
    let (_, current) = store
        .register_file(other, observation(source, b"current"))
        .unwrap();
    let saved = Excerpt {
        id: crate::markdown::new_id().unwrap(),
        version: captured,
        anchor: TextAnchor::capture("Pinned evidence", 0..6).unwrap(),
        comment: "Record the original".into(),
    };
    let independent = Excerpt {
        id: crate::markdown::new_id().unwrap(),
        ..saved.clone()
    };
    store.capture(space, &saved).unwrap();
    store.capture(other, &independent).unwrap();
    let revision = store.search_metadata_revision(space).unwrap();
    let other_revision = store.search_metadata_revision(other).unwrap();
    assert!(
        !store
            .delete_excerpt(other, &document, &saved.id, captured)
            .unwrap()
    );
    assert!(
        !store
            .delete_excerpt(space, "different-document", &saved.id, captured)
            .unwrap()
    );
    assert!(
        !store
            .delete_excerpt(space, &document, &saved.id, current)
            .unwrap()
    );
    assert_eq!(store.search_metadata_revision(space).unwrap(), revision);

    store.remove_document(space, &document).unwrap();
    assert!(store.locate_excerpt(&saved.id).unwrap().is_none());
    assert!(
        !store
            .delete_excerpt(space, &document, &saved.id, captured)
            .unwrap()
    );
    store
        .register_file(space, observation(source, b"current"))
        .unwrap();
    assert!(store.locate_excerpt(&saved.id).unwrap().is_some());
    let revision = store.search_metadata_revision(space).unwrap();
    assert!(
        store
            .delete_excerpt(space, &document, &saved.id, captured)
            .unwrap()
    );
    assert!(
        !store
            .delete_excerpt(space, &document, &saved.id, captured)
            .unwrap()
    );
    assert_eq!(store.search_metadata_revision(space).unwrap(), revision + 1);
    assert_eq!(
        store.search_metadata_revision(other).unwrap(),
        other_revision
    );
    drop(store);

    let store = Store::at(&data.0).unwrap();
    assert!(store.locate_excerpt(&saved.id).unwrap().is_none());
    assert!(store.version(captured).unwrap().is_some());
    assert_eq!(
        store.excerpts(other, &document).unwrap(),
        std::slice::from_ref(&independent)
    );
}

#[test]
fn profile_directory_witness_requires_private_directory_metadata() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let data = DataDirectory::new();
    let profile = data.0.join("knowledge");
    let first = private_profile_directory(&profile).unwrap();
    assert_eq!(first.mode() & 0o777, 0o700);
    Store::at(&profile).unwrap();
    let current = fs::symlink_metadata(&profile).unwrap();
    assert_eq!((first.dev(), first.ino()), (current.dev(), current.ino()));

    let old = data.0.join("previous");
    fs::rename(&profile, &old).unwrap();
    symlink(&old, &profile).unwrap();
    assert!(private_profile_directory(&profile).is_err());
    assert!(Store::at(&profile).is_err());

    fs::remove_file(&profile).unwrap();
    let replacement = private_profile_directory(&profile).unwrap();
    assert_ne!(
        (first.dev(), first.ino()),
        (replacement.dev(), replacement.ino())
    );
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        private_profile_directory(&profile),
        Err(StoreError::Invalid(_))
    ));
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
