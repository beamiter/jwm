//! Durable request, then no-replace publication, then registration.

use super::{
    CollectionId, FileObservation, OptionalExtension, Result, Root, SpaceId, Store, StoreError,
    TransactionBehavior, absolute_path, params,
};
use crate::{
    local_source::{
        self, Binding, LocalIdentity, LocalSourceError, PinnedFile, WITHIN_ROOT, file_identity,
        open_root, source_fingerprint,
    },
    markdown,
};
use jwm_content_core::FileVersion;
use jwm_file_core::Cancellation;
use rusqlite::Connection;
use rustix::{
    fs::{self, AtFlags, Mode, OFlags, RenameFlags},
    io::Errno,
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
};

pub(super) const SCHEMA_V12: &str = include_str!("../drafts.sql");
const PAYLOAD: &str = "payload";

struct Request<'a> {
    space: SpaceId,
    root: &'a Root,
    filename: &'a str,
    collection: Option<CollectionId>,
}

struct Witness {
    id: String,
    candidate: Vec<u8>,
    staging_identity: Vec<u8>,
}

impl Store {
    /// Create a Markdown note immediately under this attached root. Retrying
    /// the same space, root, filename and collection resumes its exact request.
    /// An existing name, including a replacement, is preserved on conflict.
    pub fn create_markdown_note(
        &mut self,
        space: SpaceId,
        root: &Root,
        filename: &str,
        collection: Option<CollectionId>,
        cancel: &Cancellation,
    ) -> Result<String> {
        self.create_local_draft(space, root, filename, collection, false, cancel)
    }

    /// Create a Canvas component through the same durable no-replace workflow.
    pub fn create_canvas_note(
        &mut self,
        space: SpaceId,
        root: &Root,
        filename: &str,
        collection: Option<CollectionId>,
        cancel: &Cancellation,
    ) -> Result<String> {
        self.create_local_draft(space, root, filename, collection, true, cancel)
    }

    fn create_local_draft(
        &mut self,
        space: SpaceId,
        root: &Root,
        filename: &str,
        collection: Option<CollectionId>,
        canvas: bool,
        cancel: &Cancellation,
    ) -> Result<String> {
        let filename_path = Path::new(filename);
        let extension = if canvas { "tsx" } else { "md" };
        if filename.len() > 255
            || filename.contains(['/', '\0'])
            || filename_path.file_stem().is_none()
            || !filename_path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        {
            return Err(StoreError::Invalid(if canvas {
                "Enter a TSX filename without directories"
            } else {
                "Enter a Markdown filename without directories"
            }));
        }
        let request = Request {
            space,
            root,
            filename,
            collection,
        };
        let witness = self.stage_note(&request, cancel)?;
        self.finish_note(&request, &witness, cancel, || Ok(()))
    }

    fn stage_note(&mut self, request: &Request<'_>, cancel: &Cancellation) -> Result<Witness> {
        check_cancel(cancel)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        request.check_scope(&tx)?;
        let root_path = absolute_path(&request.root.path)?;
        if let Some((id, candidate, collection, staging_identity)) = tx
            .query_row(
                "SELECT document,candidate,collection_id,staging_identity FROM note_creations
             WHERE space_id=? AND root_path=? AND root_identity=? AND filename=?",
                params![
                    request.space.0,
                    root_path,
                    request.root.identity,
                    request.filename
                ],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get(3)?,
                    ))
                },
            )
            .optional()?
        {
            if collection != request.collection.map(|collection| collection.0) {
                return Err(StoreError::RequestConflict);
            }
            return Ok(Witness {
                id,
                candidate,
                staging_identity,
            });
        }
        let (root, _) = root_directory(request.root)?;
        if present(&root, request.filename)? {
            return Err(occupied());
        }
        let id = markdown::new_id().map_err(io::Error::other)?;
        request.check_binding(&tx, &id, &[])?;
        let name = staging_name(&id);
        let stage = Stage::create(&root, &name)?;
        let staging_identity = strong_key(&stage.directory)?;
        let bytes = draft_bytes(request.filename, &id);
        let mut file = File::from(sys(fs::openat(
            &stage.directory,
            PAYLOAD,
            OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        ))?);
        file.write_all(bytes.as_bytes())?;
        file.sync_all()?;
        stage.directory.sync_all()?;
        root.sync_all()?;
        let candidate = strong_key(&file)?;
        check_cancel(cancel)?;
        tx.execute(
            "INSERT INTO note_creations(space_id,root_path,root_identity,filename,document,collection_id,staging_identity,candidate)
             VALUES (?,?,?,?,?,?,?,?)",
            params![request.space.0, root_path, request.root.identity, request.filename, id,
                request.collection.map(|collection| collection.0), staging_identity.as_slice(), candidate.as_slice()],
        )?;
        // A commit error can be ambiguous. Leave the verified stage recoverable.
        stage.retain();
        tx.commit()?;
        Ok(Witness {
            id,
            candidate: candidate.to_vec(),
            staging_identity: staging_identity.to_vec(),
        })
    }

    fn finish_note(
        &mut self,
        request: &Request<'_>,
        witness: &Witness,
        cancel: &Cancellation,
        after_publication: impl FnOnce() -> Result<()>,
    ) -> Result<String> {
        check_cancel(cancel)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        request.check_scope(&tx)?;
        request.check_binding(&tx, &witness.id, &witness.candidate)?;
        let version: Option<i64> = tx.query_row(
            "SELECT version_id FROM note_creations WHERE document=?",
            [&witness.id],
            |row| row.get(0),
        )?;
        let (root, root_identity) = root_directory(request.root)?;
        let relative = Path::new(request.filename);
        let name = staging_name(&witness.id);
        let bytes = draft_bytes(request.filename, &witness.id);
        if !present(&root, request.filename)? {
            if version.is_some() {
                return Err(StoreError::SourceChanged);
            }
            let stage = open_directory(&root, &name)?;
            check_private_stage(&stage)?;
            if strong_key(&stage)?.as_slice() != witness.staging_identity {
                return Err(StoreError::SourceChanged);
            }
            let staged_path = Path::new(&name).join(PAYLOAD);
            let staged = read_candidate(
                request.root,
                root_identity,
                &staged_path,
                witness,
                &bytes,
                cancel,
            )?;
            check_named_root(request.root)?;
            check_cancel(cancel)?;
            staged.verify(cancel).map_err(source_error)?;
            let named = sys(fs::statat(&stage, PAYLOAD, AtFlags::SYMLINK_NOFOLLOW))?;
            if (named.st_dev, named.st_ino) != staged.version().identity() {
                return Err(StoreError::SourceChanged);
            }
            sys(fs::renameat_with(
                &stage,
                PAYLOAD,
                &root,
                request.filename,
                RenameFlags::NOREPLACE,
            ))?;
            stage.sync_all()?;
        }

        // The output may already have been published on a previous attempt.
        // Finish a committed namespace change even if cancellation arrives now.
        root.sync_all()?;
        let complete = Cancellation::default();
        let pinned = read_candidate(
            request.root,
            root_identity,
            relative,
            witness,
            &bytes,
            &complete,
        )?;
        after_publication()?;
        let source_key = pinned.identity().key_bytes();
        let digest = Sha256::digest(bytes.as_bytes()).into();
        let fingerprint = source_fingerprint(pinned.version(), digest);
        if let Some(version) = version {
            let current = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM versions v JOIN space_documents sd ON sd.document_id=v.document_id
                 WHERE v.id=? AND sd.space_id=? AND v.fingerprint=?)",
                params![version, request.space.0, fingerprint.as_slice()], |row| row.get::<_, bool>(0),
            )?;
            pinned.verify(&complete).map_err(source_error)?;
            if !current {
                return Err(StoreError::SourceChanged);
            }
            tx.commit()?;
            remove_empty_stage(&root, &name, &witness.staging_identity);
            return Ok(witness.id.clone());
        }
        if request.notes_id(&witness.id).is_none() {
            tx.execute(
                "INSERT INTO documents(id,notes_id,current_path,source_identity) VALUES (?1,NULL,?2,?3) ON CONFLICT DO NOTHING",
                params![witness.id, request.root.path.join(relative).as_os_str().as_bytes(), source_key.as_slice()],
            )?;
        }
        let (document, version) = Self::observe_file_in(
            &tx,
            request.space,
            None,
            request.collection,
            FileObservation {
                root_path: &request.root.path,
                root_identity: &request.root.identity,
                relative_path: relative,
                source_identity: &source_key,
                version_fingerprint: &fingerprint,
                notes_id: request.notes_id(&witness.id),
            },
        )?;
        if document != witness.id {
            return Err(StoreError::RequestConflict);
        }
        tx.execute(
            "UPDATE note_creations SET version_id=?1 WHERE document=?2 AND version_id IS NULL",
            params![version.0, document],
        )?;
        pinned.verify(&complete).map_err(source_error)?;
        tx.commit()?;
        remove_empty_stage(&root, &name, &witness.staging_identity);
        Ok(document)
    }
}

impl Request<'_> {
    fn notes_id<'a>(&self, id: &'a str) -> Option<&'a str> {
        Path::new(self.filename)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            .then_some(id)
    }

    fn check_scope(&self, tx: &Connection) -> Result<()> {
        let root = absolute_path(&self.root.path)?;
        let authorized = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM roots JOIN space_roots ON roots.id=root_id
             WHERE space_id=? AND path=? AND identity=?)",
            params![self.space.0, root, self.root.identity],
            |row| row.get::<_, bool>(0),
        )?;
        if !authorized {
            return Err(StoreError::RootNotAuthorized);
        }
        if let Some(collection) = self.collection
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM collections WHERE space_id=? AND id=?)",
                params![self.space.0, collection.0],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(StoreError::RequestConflict);
        }
        Ok(())
    }

    fn check_binding(&self, tx: &Connection, id: &str, candidate: &[u8]) -> Result<()> {
        let path = self.root.path.join(self.filename);
        let path = path.as_os_str().as_bytes();
        let conflict = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM documents WHERE (id=?1 OR notes_id=?1 OR current_path=?2)
             AND NOT (id=?1 AND notes_id IS ?4 AND current_path=?2 AND source_identity=?3))",
            params![id, path, candidate, self.notes_id(id)],
            |row| row.get::<_, bool>(0),
        )?;
        if conflict {
            Err(StoreError::RequestConflict)
        } else {
            Ok(())
        }
    }
}

fn read_candidate<'a>(
    root: &'a Root,
    identity: LocalIdentity,
    path: &'a Path,
    witness: &Witness,
    bytes: &str,
    cancel: &Cancellation,
) -> Result<PinnedFile<'a>> {
    let file = local_source::pin(
        &root.path,
        identity,
        path,
        Some(Binding::Saved {
            identity_key: &witness.candidate,
            version_key: None,
        }),
        bytes.len(),
        cancel,
    )
    .map_err(source_error)?;
    if file.read_bytes(bytes.len(), cancel).map_err(source_error)? != bytes.as_bytes() {
        return Err(StoreError::SourceChanged);
    }
    Ok(file)
}

fn draft_bytes(filename: &str, id: &str) -> String {
    if Path::new(filename)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    {
        return markdown::with_identity("", id);
    }
    r#"import { Stack, Grid, H1, Text, Stat, Table, Callout, Button } from "cursor/canvas";
import { useState } from "react";

export default function ExperimentReview() {
  const [reviewed, setReviewed] = useState(false);
  return <Stack gap={12}>
    <H1>实验复盘看板</H1>
    <Text tone="secondary">记录对比对象、评测观察和后续动作。</Text>
    <Grid cols={2} gap={10}>
      <Stat label="复盘状态" value={reviewed ? "已复盘" : "待复盘"} />
      <Stat label="对比对象" value="baseline" />
    </Grid>
    <Callout tone="info" title="实验结论">在这里填写评测证据和结论。</Callout>
    <Table headers={["实验", "观察", "后续动作"]} rows={[["baseline", "待记录", "待记录"]]} />
    <Button onClick={() => setReviewed(value => !value)}>{reviewed ? "标记待复盘" : "标记已复盘"}</Button>
  </Stack>;
}
"#.into()
}

fn staging_name(id: &str) -> String {
    format!(".jwm-note-stage-{id}")
}

fn check_named_root(root: &Root) -> Result<(File, LocalIdentity)> {
    let (held, identity) = open_root(&root.path).map_err(source_error)?;
    if identity.birth_time.is_none() || identity.key_bytes().as_slice() != root.identity {
        return Err(StoreError::SourceChanged);
    }
    Ok((held, identity))
}

fn root_directory(root: &Root) -> Result<(File, LocalIdentity)> {
    let (held, identity) = check_named_root(root)?;
    Ok((open_directory(&held, ".")?, identity))
}

fn open_directory(parent: &File, name: &str) -> Result<File> {
    Ok(File::from(sys(fs::openat2(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    ))?))
}

fn present(parent: &File, filename: &str) -> Result<bool> {
    match fs::openat2(
        parent,
        filename,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    ) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn check_private_stage(directory: &File) -> Result<()> {
    let meta = directory.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(StoreError::SourceChanged);
    }
    Ok(())
}

fn strong_key(file: &File) -> Result<[u8; LocalIdentity::KEY_BYTES]> {
    let identity = file_identity(file, FileVersion::from(&file.metadata()?));
    if identity.birth_time.is_none() {
        return Err(StoreError::Invalid(
            "Draft filesystem does not report file birth time",
        ));
    }
    Ok(identity.key_bytes())
}

fn remove_empty_stage(parent: &File, name: &str, expected: &[u8]) {
    if let Ok(stage) = open_directory(parent, name)
        && check_private_stage(&stage).is_ok()
        && strong_key(&stage).is_ok_and(|key| key == expected)
        && stage.metadata().is_ok_and(|held| {
            fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|named| (named.st_dev, named.st_ino) == (held.dev(), held.ino()))
        })
    {
        let _ = fs::unlinkat(parent, name, AtFlags::REMOVEDIR);
    }
}

struct Stage<'a> {
    root: &'a File,
    name: &'a str,
    directory: File,
    cleanup: bool,
}

impl<'a> Stage<'a> {
    fn create(root: &'a File, name: &'a str) -> Result<Self> {
        sys(fs::mkdirat(root, name, Mode::RWXU))?;
        let directory = open_directory(root, name)?;
        check_private_stage(&directory)?;
        Ok(Self {
            root,
            name,
            directory,
            cleanup: true,
        })
    }

    fn retain(mut self) {
        self.cleanup = false;
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = fs::unlinkat(&self.directory, PAYLOAD, AtFlags::empty());
            if let Ok(identity) = strong_key(&self.directory) {
                remove_empty_stage(self.root, self.name, &identity);
            }
        }
    }
}

fn occupied() -> StoreError {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "The note filename is already in use",
    )
    .into()
}

fn sys<T>(result: rustix::io::Result<T>) -> Result<T> {
    result.map_err(|error| io::Error::from(error).into())
}

fn source_error(error: LocalSourceError) -> StoreError {
    match error {
        LocalSourceError::Io(error) => error.into(),
        LocalSourceError::Cancelled => io::Error::from(io::ErrorKind::Interrupted).into(),
        _ => StoreError::SourceChanged,
    }
}

fn check_cancel(cancel: &Cancellation) -> Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::from(io::ErrorKind::Interrupted).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_workspace::{attach_root, open_text, prepare_notes_launch};
    use std::{
        fs::{self, DirBuilder},
        os::unix::fs::DirBuilderExt,
        path::PathBuf,
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("jwm-new-note-{}", markdown::new_id().unwrap()));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            DirBuilder::new()
                .mode(0o700)
                .create(path.join("sources"))
                .unwrap();
            Self(path)
        }

        fn store(&self) -> Store {
            Store::at(&self.0.join("profile")).unwrap()
        }

        fn scope(&self, store: &mut Store) -> (SpaceId, Root) {
            let space = store.create_space("Research").unwrap();
            attach_root(store, space, &self.0.join("sources")).unwrap();
            (space, store.roots(space).unwrap().remove(0))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn canvas_creation_resumes_without_replacement_and_opens_as_editable_code() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        let (space, root) = fixture.scope(&mut store);
        let cancel = Cancellation::default();
        let collection = store.create_collection(space, "Experiment notes").unwrap();
        let id = store
            .create_canvas_note(space, &root, "review.canvas.tsx", Some(collection), &cancel)
            .unwrap();
        let reopened = crate::code_workspace::open_code(&mut store, space, &id, &cancel).unwrap();
        assert!(reopened.text().contains("from \"cursor/canvas\""));
        assert!(reopened.text().contains("useState"));
        assert!(reopened.text().contains("<Table"));
        assert_eq!(store.documents(space, Some(collection)).unwrap().len(), 1);
        assert_eq!(
            store
                .create_canvas_note(space, &root, "review.canvas.tsx", Some(collection), &cancel)
                .unwrap(),
            id
        );
        let path = root.path.join("review.canvas.tsx");
        fs::remove_file(&path).unwrap();
        fs::write(&path, "foreign source").unwrap();
        assert!(
            store
                .create_canvas_note(space, &root, "review.canvas.tsx", Some(collection), &cancel)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "foreign source");
        assert!(
            store
                .create_canvas_note(space, &root, "nested/review.tsx", None, &cancel)
                .is_err()
        );
        assert!(
            store
                .create_canvas_note(space, &root, "unsupported.js", None, &cancel)
                .is_err()
        );
        let canceled = Cancellation::default();
        canceled.cancel();
        assert!(
            store
                .create_canvas_note(space, &root, "canceled.tsx", None, &canceled)
                .is_err()
        );
        assert!(!root.path.join("canceled.tsx").exists());
    }

    #[test]
    fn canvas_request_resumes_after_publication_before_registration() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        let (space, root) = fixture.scope(&mut store);
        let cancel = Cancellation::default();
        let request = Request {
            space,
            root: &root,
            filename: "resume.canvas.tsx",
            collection: None,
        };
        let witness = store.stage_note(&request, &cancel).unwrap();
        assert!(
            store
                .finish_note(&request, &witness, &cancel, || Err(
                    StoreError::RequestConflict
                ))
                .is_err()
        );
        assert!(root.path.join(request.filename).is_file());
        assert!(store.documents(space, None).unwrap().is_empty());
        drop(store);
        let mut store = fixture.store();
        let document = store
            .create_canvas_note(space, &root, request.filename, None, &cancel)
            .unwrap();
        assert_eq!(document, witness.id);
        assert!(
            crate::code_workspace::open_code(&mut store, space, &document, &cancel)
                .unwrap()
                .text()
                .contains("ExperimentReview")
        );
        assert_eq!(store.documents(space, None).unwrap().len(), 1);
    }

    #[test]
    fn restart_after_publication_reuses_the_exact_note_and_its_verified_editor_handoff() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        let (space, root) = fixture.scope(&mut store);
        let collection = store.create_collection(space, "Drafts").unwrap();
        let cancel = Cancellation::default();
        let filename = "研究.md";
        let path = root.path.join(filename);
        let request = Request {
            space,
            root: &root,
            filename,
            collection: Some(collection),
        };
        let witness = store.stage_note(&request, &cancel).unwrap();
        assert!(!path.exists());
        let interruption = store.finish_note(&request, &witness, &cancel, || {
            Err(io::Error::from(io::ErrorKind::Interrupted).into())
        });
        assert!(
            matches!(interruption, Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert!(path.exists());
        assert!(store.documents(space, None).unwrap().is_empty());
        drop(store);

        let mut store = fixture.store();
        let document = store
            .create_markdown_note(space, &root, filename, Some(collection), &cancel)
            .unwrap();
        assert_eq!(document, witness.id);
        let recorded = store.documents(space, Some(collection)).unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].notes_id.as_deref(), Some(document.as_str()));
        assert_eq!(
            markdown::document_id(&fs::read_to_string(&path).unwrap()).unwrap(),
            Some(document.clone())
        );
        assert_eq!(
            store
                .create_markdown_note(space, &root, filename, Some(collection), &cancel)
                .unwrap(),
            document
        );
        assert_eq!(fs::read_dir(&root.path).unwrap().count(), 1);
        let opened = open_text(&mut store, space, &document, &cancel).unwrap();
        let handoff = prepare_notes_launch(&store, &opened, &cancel).unwrap();
        assert_eq!(handoff.file, path);
        assert_eq!(handoff.root, root.path);
        store.remove_document(space, &document).unwrap();
        assert!(
            store
                .create_markdown_note(space, &root, filename, Some(collection), &cancel)
                .is_err()
        );
        assert!(store.documents(space, None).unwrap().is_empty());
    }

    #[test]
    fn revocation_and_cancellation_preserve_pending_work_without_opening_a_replacement() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        let (space, root) = fixture.scope(&mut store);
        let cancel = Cancellation::default();
        let filename = "guarded.md";
        let path = root.path.join(filename);
        let request = Request {
            space,
            root: &root,
            filename,
            collection: None,
        };
        let witness = store.stage_note(&request, &cancel).unwrap();
        cancel.cancel();
        assert!(
            store
                .finish_note(&request, &witness, &cancel, || Ok(()))
                .is_err()
        );
        assert!(!path.exists());
        let cancel = Cancellation::default();
        store.revoke_root(space, &root.path).unwrap();
        assert!(matches!(
            store.finish_note(&request, &witness, &cancel, || Ok(())),
            Err(StoreError::RootNotAuthorized)
        ));
        assert!(!path.exists());
        attach_root(&mut store, space, &root.path).unwrap();

        let bytes = draft_bytes(request.filename, &witness.id);
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            store.create_markdown_note(space, &root, filename, None, &cancel),
            Err(StoreError::SourceChanged)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
        assert!(store.documents(space, None).unwrap().is_empty());
        fs::remove_file(&path).unwrap();
        assert_eq!(
            store
                .create_markdown_note(space, &root, filename, None, &cancel)
                .unwrap(),
            witness.id
        );
        let moved = root.path.join("moved.md");
        fs::rename(&path, moved).unwrap();
        assert!(
            store
                .create_markdown_note(space, &root, filename, None, &cancel)
                .is_err()
        );
        assert!(!path.exists());
    }

    #[test]
    fn existing_files_and_nonleaf_names_do_not_start_a_request() {
        let fixture = Fixture::new();
        let mut store = fixture.store();
        let (space, root) = fixture.scope(&mut store);
        let cancel = Cancellation::default();
        let path = root.path.join("existing.md");
        fs::write(&path, "Keep the original file.").unwrap();
        for name in ["existing.md", "../escaped.md", "/absolute.md", "paper.txt"] {
            assert!(
                store
                    .create_markdown_note(space, &root, name, None, &cancel)
                    .is_err()
            );
        }
        assert_eq!(fs::read_dir(&root.path).unwrap().count(), 1);
        assert_eq!(fs::read_to_string(path).unwrap(), "Keep the original file.");
        assert!(store.documents(space, None).unwrap().is_empty());
    }
}
