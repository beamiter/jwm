//! Rebind an existing document after a journal-confirmed namespace change.

use super::{
    OptionalExtension, Result, Root, Store, TransactionBehavior, absolute_path, decode_path, params,
};
use crate::local_source::{LocalIdentity, WITHIN_ROOT, file_identity, open_root};
use jwm_content_core::FileVersion;
use jwm_file_core::{FileIdentity, NamespaceObservation};
use rustix::{
    fs::{self, Mode, OFlags},
    io::Errno,
};
use std::{collections::BTreeMap, fs::File, os::unix::fs::MetadataExt, path::Path};

/// A regular-file transition observed after both affected directories were synced.
/// The caller supplies evidence from a confirmed native rename, while Knowledge
/// revalidates the current path, birth time, and authorization before publication.
#[derive(Clone, Copy)]
pub struct SourceMove<'a> {
    pub previous: &'a Path,
    pub current: &'a Path,
    pub previous_parent: FileIdentity,
    pub current_parent: FileIdentity,
    pub output: NamespaceObservation,
}

impl Store {
    /// Change the live route only. Keep the document ID, all owning spaces and
    /// all saved versions, including their captured paths and fingerprints.
    pub fn retarget_moved_source(&mut self, receipt: SourceMove<'_>) -> Result<bool> {
        let previous = absolute_path(receipt.previous)?;
        let current = absolute_path(receipt.current)?;
        if previous == current
            || receipt.output.mode & libc::S_IFMT != libc::S_IFREG
            || receipt.output.links != 1
            || receipt.previous_parent.device != receipt.output.metadata.file.device
            || receipt.current_parent.device != receipt.output.metadata.file.device
        {
            return Ok(false);
        }

        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((document, identity)) = transaction
            .query_row(
                "SELECT id,source_identity FROM documents WHERE current_path=?",
                [previous],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?
        else {
            return Ok(false);
        };
        if identity.len() != LocalIdentity::KEY_BYTES || identity[16] != 1 {
            return Ok(false);
        }
        let mut scopes = BTreeMap::<i64, Vec<Root>>::new();
        {
            let mut query = transaction.prepare(
                "SELECT sd.space_id,r.path,r.identity FROM space_documents sd
                 LEFT JOIN space_roots sr ON sr.space_id=sd.space_id
                 LEFT JOIN roots r ON r.id=sr.root_id WHERE sd.document_id=?",
            )?;
            let mut rows = query.query([&document])?;
            while let Some(row) = rows.next()? {
                let roots = scopes.entry(row.get(0)?).or_default();
                if let Some(path) = row.get::<_, Option<Vec<u8>>>(1)? {
                    roots.push(Root {
                        path: decode_path(path),
                        identity: row.get(2)?,
                    });
                }
            }
        }
        if scopes.is_empty()
            || transaction.execute(
                "UPDATE documents SET current_path=?1 WHERE id=?2 AND current_path=?3
                 AND source_identity=?4 AND NOT EXISTS(SELECT 1 FROM documents WHERE current_path=?1)",
                params![current, document, previous, identity],
            )? != 1
        {
            return Ok(false);
        }

        // Verify all grants while the write and its search-metadata update are private.
        // Keep the observed inodes alive until commit, including the final named leaf.
        let Some(_pins) = scopes
            .values()
            .map(|roots| verify_move(roots, &receipt, &identity))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(false);
        };
        transaction.commit()?;
        Ok(true)
    }
}

fn verify_move(
    roots: &[Root],
    receipt: &SourceMove<'_>,
    identity: &[u8],
) -> Option<(File, File, File)> {
    let old_name = receipt.previous.file_name()?;
    let new_name = receipt.current.file_name()?;
    let old_parent = authorized_parent(roots, receipt.previous, receipt.previous_parent)?;
    let new_parent = authorized_parent(roots, receipt.current, receipt.current_parent)?;
    let leaf = File::from(
        fs::openat2(
            &new_parent,
            new_name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            WITHIN_ROOT,
        )
        .ok()?,
    );
    let metadata = leaf.metadata().ok()?;
    let version = FileVersion::from(&metadata);
    let expected = receipt.output;
    if file_identity(&leaf, version).key_bytes() != identity
        || version.identity() != (expected.metadata.file.device, expected.metadata.file.inode)
        || metadata.len() != expected.metadata.size
        || metadata.mtime() != expected.metadata.mtime_seconds
        || metadata.mtime_nsec() != i64::from(expected.metadata.mtime_nanos)
        || metadata.ctime() != expected.metadata.ctime_seconds
        || metadata.ctime_nsec() != i64::from(expected.metadata.ctime_nanos)
        || metadata.mode() != expected.mode
        || metadata.uid() != expected.uid
        || metadata.gid() != expected.gid
        || metadata.nlink() != expected.links
        || !matches!(
            fs::openat2(
                &old_parent,
                old_name,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                WITHIN_ROOT,
            ),
            Err(Errno::NOENT)
        )
    {
        return None;
    }
    Some((old_parent, new_parent, leaf))
}

fn authorized_parent(roots: &[Root], path: &Path, expected: FileIdentity) -> Option<File> {
    let root = roots
        .iter()
        .filter(|root| path.starts_with(&root.path))
        .max_by_key(|root| root.path.components().count())?;
    let (held_root, current_root) = open_root(&root.path).ok()?;
    if current_root.birth_time.is_none() || current_root.key_bytes() != root.identity.as_slice() {
        return None;
    }
    let relative = path.strip_prefix(&root.path).ok()?.parent()?;
    let relative = if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    };
    let parent = File::from(
        fs::openat2(
            &held_root,
            relative,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            WITHIN_ROOT,
        )
        .ok()?,
    );
    let metadata = parent.metadata().ok()?;
    (FileVersion::from(&metadata).identity() == (expected.device, expected.inode)).then_some(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        anchors::AnchorResolution,
        local_source::root_identity,
        text_workspace::{
            CaptureSelection, attach_root, capture_selection, register_text, reopen_excerpt,
        },
    };
    use jwm_file_core::{
        Cancellation, DirectoryHandle, MoveCheckpoint, RegularMoveSource,
        move_regular_across_mounts_resumable_with_receipt,
    };
    use std::{
        cell::Cell,
        ffi::OsStr,
        fs::{self, DirBuilder},
        os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jwm-knowledge-source-move-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn finish_move<'a>(previous: &'a Path, current: &'a Path) -> SourceMove<'a> {
        let previous_path = previous.parent().unwrap();
        let current_path = current.parent().unwrap();
        let previous_parent = DirectoryHandle::open(previous_path).unwrap();
        let current_parent = DirectoryHandle::open(current_path).unwrap();
        let name = previous.file_name().unwrap();
        let selected = previous_parent
            .observe_namespace_child(name)
            .unwrap()
            .unwrap()
            .metadata
            .file;
        let output = if previous_path == current_path {
            let receipt = previous_parent
                .rename_child_recorded(previous_path, name, selected, current.file_name().unwrap())
                .unwrap()
                .unwrap();
            previous_parent.sync_entries().unwrap();
            receipt.observe_current(&current_parent).unwrap()
        } else {
            assert_eq!(current.file_name(), Some(name));
            let observed = Cell::new(None);
            move_regular_across_mounts_resumable_with_receipt(
                RegularMoveSource {
                    parent: &previous_parent,
                    displayed_parent: previous_path,
                    name,
                    identity: selected,
                },
                &current_parent,
                current_path,
                &Cancellation::default(),
                &|_| {},
                &|phase| {
                    if let MoveCheckpoint::SameMountSynced { output, .. } = phase {
                        observed.set(Some(output));
                    }
                    Ok(())
                },
            )
            .unwrap();
            observed.take().unwrap()
        };
        SourceMove {
            previous,
            current,
            previous_parent: previous_parent.identity(),
            current_parent: current_parent.identity(),
            output,
        }
    }

    #[cfg(any(feature = "image-reader", feature = "pdf-reader"))]
    fn observed_file_identity(path: &Path) -> LocalIdentity {
        let file = File::open(path).unwrap();
        file_identity(&file, FileVersion::from(&file.metadata().unwrap()))
    }

    #[test]
    fn rename_and_cross_directory_move_keep_the_captured_excerpt_and_memberships() {
        let fixture = Fixture::new();
        let before = fixture.0.join("source");
        let after = fixture.0.join("destination");
        DirBuilder::new().mode(0o700).create(&before).unwrap();
        DirBuilder::new().mode(0o700).create(&after).unwrap();
        let original = before.join("old.txt");
        let raw_name = OsStr::from_bytes(b"new-\xff.txt");
        let renamed = before.join(raw_name);
        let moved = after.join(raw_name);
        fs::write(
            &original,
            "A saved quotation stays attached to its capture.\n",
        )
        .unwrap();
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("profile")).unwrap();
        let research = store.create_space("Research").unwrap();
        let second = store.create_space("Second").unwrap();
        attach_root(&mut store, research, &fixture.0).unwrap();
        attach_root(&mut store, second, &before).unwrap();
        let opened = register_text(
            &mut store,
            research,
            &fixture.0,
            Path::new("source/old.txt"),
            &cancel,
        )
        .unwrap();
        register_text(&mut store, second, &before, Path::new("old.txt"), &cancel).unwrap();
        let document = opened.document_id();
        let collection = store.create_collection(research, "Saved").unwrap();
        store
            .set_membership(research, collection, document, true)
            .unwrap();
        let excerpt = capture_selection(
            &mut store,
            research,
            &opened,
            CaptureSelection {
                request_id: "abcdef1234567890abcdef1234567890",
                range: 2..17,
                comment: "Locally saved",
                markdown_hint: None,
            },
        )
        .unwrap();
        let captured = store.version(excerpt.version).unwrap().unwrap();
        let (_, identity) = store.document_binding(research, document).unwrap().unwrap();
        let rename = finish_move(&original, &renamed);
        if identity.len() != LocalIdentity::KEY_BYTES
            || [&fixture.0, &before, &after]
                .into_iter()
                .any(|root| root_identity(root).unwrap().birth_time.is_none())
        {
            assert!(!store.retarget_moved_source(rename).unwrap());
            return;
        }
        assert!(store.retarget_moved_source(rename).unwrap());
        assert!(!store.retarget_moved_source(rename).unwrap());

        let receipt = finish_move(&renamed, &moved);
        assert!(!store.retarget_moved_source(receipt).unwrap());
        assert_eq!(
            store.documents(research, Some(collection)).unwrap()[0].path,
            renamed
        );
        attach_root(&mut store, second, &after).unwrap();
        let mut stale = receipt;
        stale.output.metadata.ctime_nanos ^= 1;
        assert!(!store.retarget_moved_source(stale).unwrap());
        fs::write(&renamed, "Same-name replacement").unwrap();
        assert!(!store.retarget_moved_source(receipt).unwrap());
        fs::remove_file(&renamed).unwrap();
        assert!(store.retarget_moved_source(receipt).unwrap());
        assert_eq!(
            store.documents(research, Some(collection)).unwrap()[0].path,
            moved
        );
        assert_eq!(store.documents(second, None).unwrap()[0].path, moved);
        assert_eq!(store.version(excerpt.version).unwrap().unwrap(), captured);
        let restored = reopen_excerpt(&mut store, research, &excerpt, &cancel).unwrap();
        assert_eq!(restored.resolution, AnchorResolution::Exact((2..17).into()));
        assert_eq!(restored.source.unwrap().path(), moved);
    }

    #[test]
    fn optional_profile_access_never_creates_a_directory_or_database() {
        let fixture = Fixture::new();
        let profile = fixture.0.join("profile");
        assert!(Store::open_existing(&profile).unwrap().is_none());
        assert!(!profile.exists());
        DirBuilder::new().mode(0o700).create(&profile).unwrap();
        assert!(Store::open_existing(&profile).unwrap().is_none());
        assert!(!profile.join("knowledge.sqlite").exists());
        let store = Store::at(&profile).unwrap();
        let saved = store.create_space("Saved").unwrap();
        let reopened = Store::open_existing(&profile).unwrap().unwrap();
        assert_eq!(reopened.create_space("Saved").unwrap(), saved);
    }

    #[cfg(feature = "image-reader")]
    #[test]
    fn moved_image_reopens_only_when_its_full_saved_bytes_match() {
        use crate::image_anchors::ImageSelection;
        use crate::image_workspace::{
            self, CollectImage, ImageCapture, ImageResolution, PreviewSize,
        };
        use std::io::Write;

        let fixture = Fixture::new();
        let original = fixture.0.join("capture.jpg");
        let renamed = fixture.0.join("evidence.jpg");
        let jpeg = include_bytes!(
            "../../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"
        );
        fs::write(&original, jpeg).unwrap();
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("profile")).unwrap();
        let space = store.create_space("Image evidence").unwrap();
        attach_root(&mut store, space, &fixture.0).unwrap();
        let identity = observed_file_identity(&original);
        let opened = image_workspace::register_expected_image(
            &mut store,
            space,
            &fixture.0,
            Path::new("capture.jpg"),
            identity.file_identity(),
            CollectImage {
                collection: None,
                size: PreviewSize::Original,
            },
            &cancel,
        )
        .unwrap();
        let excerpt = image_workspace::capture_selection(
            &mut store,
            space,
            &opened,
            ImageCapture {
                request_id: "abcdef1234567890abcdef1234567890",
                selection: ImageSelection::Whole,
                comment: "Verified pixels",
            },
        )
        .unwrap();
        let capture = store.version(excerpt.version).unwrap().unwrap();
        let receipt = finish_move(&original, &renamed);
        if identity.birth_time.is_none() || root_identity(&fixture.0).unwrap().birth_time.is_none()
        {
            assert!(!store.retarget_moved_source(receipt).unwrap());
            return;
        }
        assert!(store.retarget_moved_source(receipt).unwrap());
        let restored = image_workspace::reopen_excerpt(
            &store,
            space,
            &excerpt,
            PreviewSize::Original,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            restored.resolution,
            ImageResolution::Exact(ImageSelection::Whole)
        );
        assert_eq!(restored.source.unwrap().path(), renamed);

        fs::OpenOptions::new()
            .append(true)
            .open(&renamed)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        let edited = image_workspace::reopen_excerpt(
            &store,
            space,
            &excerpt,
            PreviewSize::Original,
            &cancel,
        )
        .unwrap();
        assert_eq!(edited.resolution, ImageResolution::VersionChanged);
        assert!(edited.source.is_none());
        assert_eq!(store.version(excerpt.version).unwrap().unwrap(), capture);
    }

    #[cfg(feature = "pdf-reader")]
    #[test]
    #[ignore = "requires the installed Poppler PDF tools"]
    fn moved_pdf_with_identical_bytes_uses_the_captured_physical_page() {
        use crate::pdf_anchors::PdfResolution;
        use crate::pdf_workspace::{self, PdfSelection};

        let fixture = Fixture::new();
        let original = fixture.0.join("original.pdf");
        let renamed = fixture.0.join("evidence.pdf");
        fs::write(
            &original,
            include_bytes!("../../../jwm_pdf/tests/fixtures/layout.pdf"),
        )
        .unwrap();
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("profile")).unwrap();
        let space = store.create_space("PDF evidence").unwrap();
        attach_root(&mut store, space, &fixture.0).unwrap();
        let identity = observed_file_identity(&original);
        let opened = pdf_workspace::register_expected_pdf(
            &mut store,
            space,
            &fixture.0,
            Path::new("original.pdf"),
            identity.file_identity(),
            None,
            &cancel,
        )
        .unwrap();
        let page = pdf_workspace::read_page(&mut store, &opened, 2, 320, &cancel).unwrap();
        let quote = "Rotated evidence";
        let start = page.text().find(quote).unwrap();
        let excerpt = pdf_workspace::capture_selection(
            &mut store,
            space,
            &page,
            PdfSelection {
                request_id: "abcdef1234567890abcdef1234567890",
                range: start..start + quote.len(),
                comment: "Verified text",
            },
        )
        .unwrap();
        let capture = store.version(excerpt.version).unwrap().unwrap();
        let receipt = finish_move(&original, &renamed);
        if identity.birth_time.is_none() || root_identity(&fixture.0).unwrap().birth_time.is_none()
        {
            assert!(!store.retarget_moved_source(receipt).unwrap());
            return;
        }
        assert!(store.retarget_moved_source(receipt).unwrap());
        let restored =
            pdf_workspace::reopen_excerpt(&mut store, space, &excerpt, 320, &cancel).unwrap();
        assert!(
            matches!(restored.resolution, PdfResolution::Exact(location) if location.page_index == 1)
        );
        let page = restored.page.unwrap();
        assert_eq!(page.document().path(), renamed);
        assert_eq!(page.page_number(), 2);
        assert_eq!(store.version(excerpt.version).unwrap().unwrap(), capture);
    }
}
