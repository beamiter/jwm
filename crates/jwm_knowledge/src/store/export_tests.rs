use super::{DATABASE, ExportSummary, MANIFEST, PendingBundle};
use crate::{
    local_source, markdown,
    store::{LocatedExcerpt, ReadingState, SavedExcerpt, SpaceId, Store, StoreError},
    text_workspace::{self, CaptureSelection, OpenText},
};
use jwm_file_core::{Cancellation, FileIdentity};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, DirBuilder},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
};

const NOTE_ID: &str = "11111111111111111111111111111111";
const EXCERPT_ID: &str = "22222222222222222222222222222222";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "jwm-knowledge-export-test-{}",
            markdown::new_id().unwrap()
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn store(&self) -> Store {
        Store::at(&self.0.join("profile")).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn file_identity(path: &Path) -> FileIdentity {
    let metadata = fs::metadata(path).unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn attach(store: &mut Store, space: SpaceId, path: &Path) {
    fs::create_dir(path).unwrap();
    text_workspace::attach_root(store, space, path).unwrap();
}

fn save_quote(
    store: &mut Store,
    space: SpaceId,
    note: &OpenText,
    id: &str,
) -> crate::store::Excerpt {
    let quote = "测量证据";
    let start = note.text().find(quote).unwrap();
    text_workspace::capture_selection(
        store,
        space,
        note,
        CaptureSelection {
            request_id: id,
            range: start..start + quote.len(),
            comment: "Verify the control",
            markdown_hint: None,
        },
    )
    .unwrap()
}

fn records(path: &Path) -> Vec<Value> {
    fs::read_to_string(path.join(MANIFEST))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn has_record(records: &[Value], kind: &str, predicate: impl Fn(&Value) -> bool) -> bool {
    records
        .iter()
        .any(|value| value["record"] == kind && predicate(value))
}

fn snapshot(path: &Path) -> Store {
    Store(
        Connection::open_with_flags(
            path.join(DATABASE),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .unwrap(),
    )
}

fn encoded(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn assert_no_staging(parent: &Path) {
    assert!(fs::read_dir(parent).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .as_bytes()
            .starts_with(b".jwm-knowledge-export-")
    }));
}

#[test]
fn bundle_preserves_private_durable_records_raw_paths_and_exact_note_bytes() {
    let scratch = Scratch::new();
    let mut store = scratch.store();
    let space = store.create_space("Field notes").unwrap();
    let collection = store.create_collection(space, "Controls").unwrap();
    let root = scratch.0.join(OsStr::from_bytes(b"source-\x80"));
    attach(&mut store, space, &root);
    let name = Path::new(OsStr::from_bytes(b"notebook-\x81.md"));
    let path = root.join(name);
    let link = markdown::excerpt_reference(EXCERPT_ID).unwrap();
    let note = format!(
        "# Calibrated source\r\n\r\n<!-- jwm-document-id: {NOTE_ID} -->\r\n\r\n有测量证据。\r\n{link}\r\n"
    );
    fs::write(&path, note.as_bytes()).unwrap();

    let cancel = Cancellation::default();
    let opened = text_workspace::register_expected_text(
        &mut store,
        space,
        &root,
        name,
        file_identity(&path),
        Some(collection),
        &cancel,
    )
    .unwrap();
    let document = opened.document_id();
    store
        .set_reading_state(space, document, ReadingState::Reading)
        .unwrap();
    let excerpt = save_quote(&mut store, space, &opened, EXCERPT_ID);
    let version = store.version(excerpt.version).unwrap().unwrap();
    let destination = scratch.0.join(OsStr::from_bytes(b"portable-\x82.backup"));
    assert!(!destination.exists());
    assert_eq!(
        store.export_bundle(&destination, false, &cancel).unwrap(),
        ExportSummary {
            copied_sources: 1,
            unavailable_sources: 0
        }
    );
    assert_no_staging(&scratch.0);

    let copied = Path::new("sources").join(document).join(name);
    assert_eq!(
        fs::read(destination.join(&copied)).unwrap(),
        note.as_bytes()
    );
    for folder in [
        &destination,
        &destination.join("sources"),
        &destination.join("sources").join(document),
    ] {
        let metadata = fs::symlink_metadata(folder).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.mode() & 0o777, 0o700);
    }
    for file in [Path::new(DATABASE), Path::new(MANIFEST), &copied] {
        let metadata = fs::symlink_metadata(destination.join(file)).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.mode() & 0o777, 0o600);
    }
    let snapshot = snapshot(&destination);
    assert_eq!(snapshot.spaces().unwrap(), [(space, "Field notes".into())]);
    assert_eq!(
        snapshot.collections(space).unwrap(),
        [(collection, "Controls".into())]
    );
    assert_eq!(snapshot.roots(space).unwrap(), store.roots(space).unwrap());
    assert_eq!(
        snapshot.documents(space, Some(collection)).unwrap(),
        store.documents(space, Some(collection)).unwrap()
    );
    assert_eq!(
        snapshot.version(excerpt.version).unwrap(),
        Some(version.clone())
    );
    assert_eq!(
        snapshot.locate_excerpt(EXCERPT_ID).unwrap(),
        Some(LocatedExcerpt {
            space,
            document: document.into(),
            path: path.clone(),
            excerpt: SavedExcerpt::Text(excerpt.clone()),
        })
    );

    let records = records(&destination);
    assert_eq!(records[0]["record"], "header");
    assert_eq!(records[0]["format_version"], 1);
    assert_eq!(records[0]["database"], DATABASE);
    assert!(has_record(&records, "space", |value| value["name"] == "Field notes"));
    assert!(has_record(&records, "root", |value| {
        value["path_hex"] == encoded(root.as_os_str().as_bytes())
    }));
    assert!(has_record(&records, "space_document", |value| {
        value["document_id"] == document && value["reading_state"] == "reading"
    }));
    assert!(has_record(
        &records,
        "membership",
        |value| value["document_id"] == document
    ));
    assert!(has_record(&records, "document", |value| {
        value["id"] == document
            && value["notes_id"] == NOTE_ID
            && value["current_path_hex"] == encoded(path.as_os_str().as_bytes())
    }));
    let version_row = records
        .iter()
        .find(|value| value["record"] == "version" && value["document_id"] == document)
        .unwrap();
    assert_eq!(
        version_row["fingerprint_hex"],
        encoded(&version.fingerprint)
    );
    assert_eq!(
        version_row["captured_path_hex"],
        encoded(path.as_os_str().as_bytes())
    );
    assert!(has_record(&records, "excerpt", |value| {
        value["id"] == EXCERPT_ID
            && value["version_id"] == version_row["id"]
            && value["anchor_kind"] == "text"
            && value["anchor"] == serde_json::to_value(&excerpt.anchor).unwrap()
            && value["comment"] == excerpt.comment
    }));
    assert!(has_record(&records, "source_copy", |value| {
        value["document_id"] == document
            && value["byte_length"] == note.len() as u64
            && value["sha256"] == encoded(&Sha256::digest(note.as_bytes()))
            && value["relative_path_hex"] == encoded(copied.as_os_str().as_bytes())
    }));
}

#[test]
fn bundle_keeps_offline_and_replaced_source_metadata_without_copying_other_bytes() {
    let scratch = Scratch::new();
    let mut store = scratch.store();
    let space = store.create_space("Evidence").unwrap();
    let offline_root = scratch.0.join("offline");
    let replaced_root = scratch.0.join("replaced");
    attach(&mut store, space, &offline_root);
    attach(&mut store, space, &replaced_root);
    let cancel = Cancellation::default();
    let name = Path::new("study.md");
    let registered = |store: &mut Store, root: &Path| {
        fs::write(root.join(name), "# Trial\n\n测量证据").unwrap();
        text_workspace::register_text(store, space, root, name, &cancel).unwrap()
    };
    let offline = registered(&mut store, &offline_root);
    let replaced = registered(&mut store, &replaced_root);
    let offline_excerpt = save_quote(&mut store, space, &offline, EXCERPT_ID);
    let replaced_id = "33333333333333333333333333333333";
    let replaced_excerpt = save_quote(&mut store, space, &replaced, replaced_id);
    fs::rename(&offline_root, scratch.0.join("detached")).unwrap();
    let replaced_path = replaced_root.join(name);
    let old = scratch.0.join("old.md");
    fs::rename(&replaced_path, &old).unwrap();
    fs::copy(&old, &replaced_path).unwrap();
    assert_ne!(file_identity(&old), file_identity(&replaced_path));

    let destination = scratch.0.join("metadata-backup");
    assert_eq!(
        store.export_bundle(&destination, true, &cancel).unwrap(),
        ExportSummary {
            copied_sources: 0,
            unavailable_sources: 2
        }
    );
    assert!(
        fs::read_dir(destination.join("sources"))
            .unwrap()
            .next()
            .is_none()
    );
    let records = records(&destination);
    let database = snapshot(&destination);
    for (note, excerpt) in [(&offline, &offline_excerpt), (&replaced, &replaced_excerpt)] {
        assert!(has_record(&records, "source_unavailable", |value| {
            value["document_id"] == note.document_id()
        }));
        assert!(has_record(&records, "excerpt", |value| value["id"] == excerpt.id));
        assert_eq!(
            database
                .locate_excerpt(&excerpt.id)
                .unwrap()
                .unwrap()
                .excerpt,
            SavedExcerpt::Text(excerpt.clone())
        );
        assert_eq!(
            database.version(excerpt.version).unwrap(),
            store.version(excerpt.version).unwrap()
        );
    }
    assert!(!has_record(&records, "source_copy", |_| true));
    assert_no_staging(&scratch.0);
}

#[test]
fn bundle_copies_the_verified_pdf_only_when_originals_are_requested() {
    use crate::{
        pdf_anchors::{PdfAnchor, PdfPageSize, PdfPageText, PdfRect, PdfWordBox},
        store::{FileObservation, PdfExcerpt},
    };

    const PDF: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/layout.pdf");
    let scratch = Scratch::new();
    let mut store = scratch.store();
    let space = store.create_space("Reference documents").unwrap();
    let root = scratch.0.join("reference");
    attach(&mut store, space, &root);
    let name = Path::new("paper.pdf");
    let path = root.join(name);
    fs::write(&path, PDF).unwrap();
    let cancel = Cancellation::default();
    let root_identity = local_source::root_identity(&root).unwrap();
    let pinned = local_source::pin(
        &root,
        root_identity,
        name,
        Some(local_source::Binding::Selection(file_identity(&path))),
        PDF.len(),
        &cancel,
    )
    .unwrap();
    let original = pinned.read_bytes(PDF.len(), &cancel).unwrap();
    let fingerprint =
        local_source::source_fingerprint(pinned.version(), Sha256::digest(original).into());
    let source_key = local_source::source_key(pinned.identity(), &fingerprint);
    let (document, version) = store
        .register_file(
            space,
            FileObservation {
                root_path: &root,
                root_identity: &root_identity.key_bytes(),
                relative_path: name,
                source_identity: &source_key,
                version_fingerprint: &fingerprint,
                notes_id: None,
            },
        )
        .unwrap();
    drop(pinned);
    let words = [
        PdfWordBox {
            range: 0..5,
            bounds: PdfRect::from_points(36.0, 40.0, 66.0, 53.0).unwrap(),
        },
        PdfWordBox {
            range: 6..14,
            bounds: PdfRect::from_points(67.0, 40.0, 122.0, 53.0).unwrap(),
        },
    ];
    let page = PdfPageText::new(
        0,
        None,
        PdfPageSize::from_points(200.0, 160.0).unwrap(),
        "Café evidence",
        &words,
    )
    .unwrap();
    let excerpt = PdfExcerpt {
        id: EXCERPT_ID.into(),
        version,
        anchor: PdfAnchor::capture(&page, 0..14).unwrap(),
        comment: "Reference excerpt".into(),
    };
    store.capture_pdf(space, &excerpt).unwrap();

    let ordinary = scratch.0.join("default");
    assert_eq!(
        store.export_bundle(&ordinary, false, &cancel).unwrap(),
        ExportSummary::default()
    );
    assert!(
        fs::read_dir(ordinary.join("sources"))
            .unwrap()
            .next()
            .is_none()
    );
    assert_eq!(
        snapshot(&ordinary)
            .locate_excerpt(EXCERPT_ID)
            .unwrap()
            .unwrap()
            .excerpt,
        SavedExcerpt::Pdf(excerpt)
    );
    let with_pdf = scratch.0.join("with-originals");
    assert_eq!(
        store.export_bundle(&with_pdf, true, &cancel).unwrap(),
        ExportSummary {
            copied_sources: 1,
            unavailable_sources: 0
        }
    );
    let portable = Path::new("sources").join(&document).join(name);
    assert_eq!(fs::read(with_pdf.join(&portable)).unwrap(), PDF);
    assert!(has_record(&records(&with_pdf), "source_copy", |value| {
        value["document_id"] == document
            && value["byte_length"] == PDF.len() as u64
            && value["relative_path_hex"] == encoded(portable.as_os_str().as_bytes())
    }));

    store.revoke_root(space, &root).unwrap();
    let revoked = scratch.0.join("after-revocation");
    assert_eq!(
        store.export_bundle(&revoked, true, &cancel).unwrap(),
        ExportSummary {
            copied_sources: 0,
            unavailable_sources: 1
        }
    );
    assert!(path.exists());
    assert!(!revoked.join(portable).exists());
    assert!(
        snapshot(&revoked)
            .locate_excerpt(EXCERPT_ID)
            .unwrap()
            .is_some()
    );
}

#[test]
fn bundle_cancellation_and_publication_races_never_overwrite_an_existing_destination() {
    let scratch = Scratch::new();
    let store = scratch.store();
    let destination = scratch.0.join("backup");
    let cancelled = Cancellation::default();
    cancelled.cancel();
    assert!(matches!(
        store.export_bundle(&destination, false, &cancelled),
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::Interrupted
    ));
    assert!(!destination.exists());
    assert_no_staging(&scratch.0);

    let bundle = PendingBundle::new(&destination).unwrap();
    let staging = scratch.0.join(&bundle.staging_name);
    fs::write(bundle.path.join("snapshot"), b"complete staged backup").unwrap();
    assert!(staging.is_dir());
    assert!(!destination.exists());
    fs::create_dir(&destination).unwrap();
    let sentinel = destination.join("existing");
    fs::write(&sentinel, b"owner's bytes").unwrap();
    assert!(matches!(
        bundle.publish(),
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists
    ));
    assert!(!staging.exists());
    assert_eq!(fs::read(&sentinel).unwrap(), b"owner's bytes");
    assert!(!destination.join("snapshot").exists());
    assert!(matches!(
        store.export_bundle(&destination, false, &Cancellation::default()),
        Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read(sentinel).unwrap(), b"owner's bytes");
    assert_no_staging(&scratch.0);
}
