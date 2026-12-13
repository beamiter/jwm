//! Publish a portable backup of the durable profile and verified source copies.

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;

#[path = "notebook_export.rs"]
mod notebook;
pub use notebook::{NotebookExportSummary, export_notebook};

use super::{Result, Root, SpaceId, Store, StoreError, decode_path, valid_id};
use crate::{local_source, markdown, text_workspace};
use jwm_file_core::Cancellation;
use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
    types::ValueRef,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const DATABASE: &str = "knowledge.sqlite";
const MANIFEST: &str = "records.jsonl";
const TABLES: &[(&str, &str)] = &[
    ("space", "SELECT id, name, root_revision FROM spaces ORDER BY id"),
    ("root", "SELECT id, path AS path_hex, identity AS identity_hex FROM roots ORDER BY id"),
    ("space_root", "SELECT space_id, root_id FROM space_roots ORDER BY space_id, root_id"),
    ("collection", "SELECT id, space_id, name FROM collections ORDER BY id"),
    ("smart_collection", "SELECT space_id, name, query FROM smart_collections ORDER BY space_id, name"),
    ("remote_mark", "SELECT space_id,root,uri,starred,label,note,updated_at FROM remote_marks ORDER BY space_id,root,uri"),
    ("remote_source", "SELECT space_id, uri FROM remote_sources ORDER BY space_id, uri"),
    ("remote_ssh_profile", "SELECT space_id, uri, alias, profile FROM remote_ssh_profiles ORDER BY space_id, uri"),
    ("recent_source", "SELECT space_id, kind, root AS root_hex, root_identity AS root_identity_hex, target AS target_hex, file_identity AS file_identity_hex, opened FROM recent_sources ORDER BY space_id, opened DESC"),
    ("source_view", "SELECT space_id, name, settings FROM source_views ORDER BY space_id, name"),
    ("source_mark", "SELECT space_id, root_id, path AS path_hex, starred, label, note, updated_at FROM source_marks ORDER BY space_id, path"),
    ("web_link", "SELECT id, space_id, url, description FROM web_links ORDER BY space_id, url"),
    ("document", "SELECT id, notes_id, current_path AS current_path_hex FROM documents ORDER BY id"),
    ("space_document", "SELECT space_id, document_id,
        CASE reading_state WHEN 0 THEN 'inbox' WHEN 1 THEN 'reading' ELSE 'organized' END AS reading_state
        FROM space_documents ORDER BY space_id, document_id"),
    ("membership", "SELECT space_id, collection_id, document_id
        FROM memberships ORDER BY space_id, collection_id, document_id"),
    ("document_tag", "SELECT space_id, document_id, tag FROM document_tags
        ORDER BY space_id, document_id, tag"),
    ("version", "SELECT id, document_id, fingerprint AS fingerprint_hex, captured_path AS captured_path_hex
        FROM versions ORDER BY id"),
    ("excerpt", "SELECT id, space_id, version_id, anchor_kind, anchor_json AS anchor, comment
        FROM excerpts ORDER BY rowid"),
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExportSummary {
    pub copied_sources: usize,
    pub unavailable_sources: usize,
}

impl Store {
    /// Export the current durable profile into a new directory. Markdown and
    /// collected text are included by default. `include_originals` also copies
    /// other collected files that can still be verified through an attached root.
    pub fn export_bundle(
        &self,
        destination: &Path,
        include_originals: bool,
        cancel: &Cancellation,
    ) -> Result<ExportSummary> {
        check(cancel)?;
        let bundle = PendingBundle::new(destination)?;
        let snapshot = self.export_snapshot(&bundle.path.join(DATABASE), cancel)?;
        let mut manifest = BufWriter::new(private_file(&bundle.path.join(MANIFEST))?);
        line(
            &mut manifest,
            &json!({"record": "header", "format_version": 1, "database": DATABASE}),
        )?;
        for &(name, sql) in TABLES {
            write_table(&mut manifest, &snapshot, name, sql, cancel)?;
        }
        let summary = self.export_sources(
            &snapshot,
            &bundle.path,
            &mut manifest,
            include_originals,
            cancel,
        )?;
        drop(snapshot);
        manifest.flush()?;
        manifest.get_ref().sync_all()?;
        check(cancel)?;
        bundle.publish()?;
        Ok(summary)
    }

    fn export_snapshot(&self, path: &Path, cancel: &Cancellation) -> Result<Self> {
        let file = private_file(path)?;
        // The parent is a held private directory named through /proc/self/fd.
        // SQLite's NOFOLLOW rejects that descriptor path before opening the file.
        let mut replica = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let source = self.0.unchecked_transaction()?;
        source.query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
            row.get::<_, i64>(0)
        })?;
        {
            let backup = Backup::new(&source, &mut replica)?;
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                check(cancel)?;
                match backup.step(256)? {
                    StepResult::Done => break,
                    StepResult::More => {}
                    _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                    _ => {
                        return Err(io::Error::other(
                            "Knowledge database stayed busy during export",
                        )
                        .into());
                    }
                }
            }
        }
        source.commit()?;
        file.sync_all()?;
        Ok(Store(replica))
    }

    fn export_sources(
        &self,
        snapshot: &Store,
        bundle: &Path,
        manifest: &mut impl Write,
        include_originals: bool,
        cancel: &Cancellation,
    ) -> Result<ExportSummary> {
        let mut summary = ExportSummary::default();
        let mut documents = snapshot.0.prepare(
            "SELECT id, current_path, source_identity FROM documents d WHERE EXISTS
                (SELECT 1 FROM space_documents sd WHERE sd.document_id = d.id) ORDER BY id",
        )?;
        let copies = bundle.join("sources");
        private_directory(&copies)?;
        let mut rows = documents.query([])?;
        while let Some(row) = rows.next()? {
            check(cancel)?;
            let id: String = row.get(0)?;
            let path = decode_path(row.get(1)?);
            let identity: Vec<u8> = row.get(2)?;
            if !include_originals && !text_workspace::supports_text(&path) {
                continue;
            }
            if !valid_id(&id) {
                return Err(StoreError::Invalid(
                    "Invalid document ID in knowledge backup",
                ));
            }
            let source = ExportSource {
                id: &id,
                path: &path,
                identity: &identity,
            };
            if let Some(version) = self.try_export_source(snapshot, &source, &copies, cancel)? {
                summary.copied_sources += 1;
                line(
                    manifest,
                    &json!({
                        "record": "source_copy", "document_id": id,
                        "relative_path_hex": hex(version.relative_path.as_os_str().as_bytes()),
                        "byte_length": version.byte_length, "sha256": hex(&version.digest),
                    }),
                )?;
            } else {
                summary.unavailable_sources += 1;
                line(
                    manifest,
                    &json!({"record": "source_unavailable", "document_id": id}),
                )?;
            }
        }
        File::open(copies)?.sync_all()?;
        Ok(summary)
    }

    fn try_export_source(
        &self,
        snapshot: &Store,
        source: &ExportSource<'_>,
        destination: &Path,
        cancel: &Cancellation,
    ) -> Result<Option<CopiedSource>> {
        let Some(binding) = SourceBinding::from_key(source.identity) else {
            return Ok(None);
        };
        let Some(name) = source.path.file_name() else {
            return Ok(None);
        };
        let mut memberships = snapshot.0.prepare(
            "SELECT space_id FROM space_documents WHERE document_id = ? ORDER BY space_id",
        )?;
        let mut spaces = memberships.query([source.id])?;
        while let Some(row) = spaces.next()? {
            let space = SpaceId(row.get(0)?);
            let authorization = snapshot.root_authorization(space)?;
            let verified = || -> Result<bool> {
                Ok(self.root_authorization(space)? == authorization
                    && self
                        .document_binding(space, source.id)?
                        .is_some_and(|(path, key)| path == source.path && key == source.identity))
            };
            let Some(root) = closest_root(&authorization.1, source.path) else {
                continue;
            };
            if !verified()? {
                continue;
            }
            let relative = source.path.strip_prefix(&root.path).unwrap();
            let Ok(root_identity) = local_source::root_identity(&root.path) else {
                continue;
            };
            if root.identity != root_identity.key_bytes() {
                continue;
            }
            let Ok(file) = local_source::pin(
                &root.path,
                root_identity,
                relative,
                Some(local_source::Binding::Saved {
                    identity_key: binding.identity,
                    version_key: binding.metadata,
                }),
                usize::MAX,
                cancel,
            ) else {
                continue;
            };

            let document_dir = destination.join(source.id);
            private_directory(&document_dir)?;
            let item_path = document_dir.join(name);
            let mut output = private_file(&item_path)?;
            let copy = copy_version(&file, &mut output, &binding, cancel)?;
            if let Some((byte_length, digest)) = copy
                && verified()?
            {
                output.sync_all()?;
                File::open(document_dir)?.sync_all()?;
                return Ok(Some(CopiedSource {
                    relative_path: Path::new("sources").join(source.id).join(name),
                    byte_length,
                    digest,
                }));
            }
            fs::remove_dir_all(document_dir)?;
            check(cancel)?;
        }
        Ok(None)
    }
}

struct ExportSource<'a> {
    id: &'a str,
    path: &'a Path,
    identity: &'a [u8],
}

struct CopiedSource {
    relative_path: PathBuf,
    byte_length: u64,
    digest: [u8; 32],
}

struct SourceBinding<'a> {
    identity: &'a [u8],
    metadata: Option<&'a [u8]>,
    digest: Option<&'a [u8]>,
}

impl<'a> SourceBinding<'a> {
    fn from_key(key: &'a [u8]) -> Option<Self> {
        if let Some((identity, fallback)) = local_source::split_source_key(key) {
            return Some(Self {
                identity,
                metadata: fallback.map(|bytes| &bytes[..local_source::METADATA_BYTES]),
                digest: fallback.map(|bytes| &bytes[local_source::METADATA_BYTES..]),
            });
        }
        #[cfg(feature = "media-reader")]
        if let Some((identity, metadata)) = crate::media_workspace::split_media_source_key(key) {
            return Some(Self {
                identity,
                metadata,
                digest: None,
            });
        }
        None
    }
}

fn closest_root<'a>(roots: &'a [Root], source: &Path) -> Option<&'a Root> {
    roots
        .iter()
        .filter(|root| source.starts_with(&root.path))
        .max_by_key(|root| root.path.components().count())
}

fn copy_version(
    file: &local_source::PinnedFile<'_>,
    output: &mut File,
    binding: &SourceBinding<'_>,
    cancel: &Cancellation,
) -> Result<Option<(u64, [u8; 32])>> {
    let Ok(input) = file.clone_input() else {
        return Ok(None);
    };
    let byte_length = file.version().byte_len();
    let mut input = input.take(byte_length);
    let mut buffer = [0; 128 * 1024];
    let mut hash = Sha256::new();
    while input.limit() != 0 {
        check(cancel)?;
        let count = match input.read(&mut buffer) {
            Ok(0) => return Ok(None),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(None),
        };
        output.write_all(&buffer[..count])?;
        hash.update(&buffer[..count]);
    }
    let digest: [u8; 32] = hash.finalize().into();
    if binding.digest.is_some_and(|expected| expected != digest) || file.verify(cancel).is_err() {
        return Ok(None);
    }
    Ok(Some((byte_length, digest)))
}

fn write_table(
    output: &mut impl Write,
    snapshot: &Store,
    name: &str,
    sql: &str,
    cancel: &Cancellation,
) -> Result<()> {
    let mut statement = snapshot.0.prepare(sql)?;
    let columns = statement
        .column_names()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        check(cancel)?;
        let mut object = Map::new();
        object.insert("record".into(), name.into());
        for (index, column) in columns.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => value.into(),
                ValueRef::Blob(value) => hex(value).into(),
                ValueRef::Text(value) if column == "anchor" => serde_json::from_slice(value)?,
                ValueRef::Text(_) => row.get::<_, String>(index)?.into(),
                ValueRef::Real(value) => value.into(),
            };
            object.insert(column.clone(), value);
        }
        line(output, &Value::Object(object))?;
    }
    Ok(())
}

fn line(output: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        encoded.push(DIGITS[usize::from(byte >> 4)] as char);
        encoded.push(DIGITS[usize::from(byte & 15)] as char);
    }
    encoded
}

fn check(cancel: &Cancellation) -> Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "Knowledge export cancelled"))?;
    Ok(())
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn private_directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

struct PendingBundle<'a> {
    parent: File,
    staging: File,
    staging_name: String,
    destination_name: &'a OsStr,
    path: PathBuf,
    published: bool,
}

impl<'a> PendingBundle<'a> {
    fn new(destination: &'a Path) -> Result<Self> {
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(parent)?;
        Self::in_parent(destination, parent)
    }

    fn in_parent(destination: &'a Path, parent: File) -> Result<Self> {
        let name = destination
            .file_name()
            .ok_or(StoreError::Invalid("Choose a new backup directory"))?;
        let directory = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
        match fs::symlink_metadata(directory.join(name)) {
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists).into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let request = markdown::new_id().map_err(io::Error::other)?;
        let staging_name = format!(".jwm-knowledge-export-{request}");
        let named = directory.join(&staging_name);
        private_directory(&named)?;
        let staging = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&named)?;
        let metadata = staging.metadata()?;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(StoreError::Invalid(
                "Knowledge backup directory must be private",
            ));
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", staging.as_raw_fd()));
        Ok(Self {
            parent,
            staging,
            staging_name,
            destination_name: name,
            path,
            published: false,
        })
    }

    fn publish(mut self) -> Result<()> {
        use rustix::fs::{RenameFlags, renameat_with};
        self.staging.sync_all()?;
        if !self.matches_staging_directory()? {
            return Err(StoreError::Invalid(
                "Knowledge backup directory changed during export",
            ));
        }
        renameat_with(
            &self.parent,
            &self.staging_name,
            &self.parent,
            self.destination_name,
            RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        self.published = true;
        self.parent.sync_all()?;
        Ok(())
    }

    fn named_staging_directory(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.parent.as_raw_fd())).join(&self.staging_name)
    }

    fn matches_staging_directory(&self) -> io::Result<bool> {
        let named = fs::symlink_metadata(self.named_staging_directory())?;
        let held = self.staging.metadata()?;
        Ok(named.is_dir() && named.dev() == held.dev() && named.ino() == held.ino())
    }
}

impl Drop for PendingBundle<'_> {
    fn drop(&mut self) {
        if !self.published && matches!(self.matches_staging_directory(), Ok(true)) {
            let _ = fs::remove_dir_all(self.named_staging_directory());
        }
    }
}
