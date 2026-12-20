//! Durable knowledge records. Filesystem access and index rebuilds are separate
//! from this database. Source observations come from verified file operations.

#[cfg(feature = "image-reader")]
use crate::image_anchors::ImageAnchor;
#[cfg(feature = "media-reader")]
use crate::media_anchors::MediaAnchor;
use crate::{anchors::TextAnchor, markdown::valid_id, pdf_anchors::PdfAnchor};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    ffi::OsString,
    fs::{self, DirBuilder, OpenOptions},
    io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

const SCHEMA_VERSION: i64 = 17;
const APPLICATION_ID: i64 = 0x4a574d4b;
const EXCERPTS_SCHEMA: &str = include_str!("excerpts.sql");
// Every local profile supports migration and export of saved link records.
const WEB_LINKS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS web_links (
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    url TEXT NOT NULL,
    id TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16))))
        CHECK (length(id) = 32 AND id NOT GLOB '*[^0-9a-f]*'),
    description TEXT NOT NULL,
    PRIMARY KEY (space_id, url)
) STRICT, WITHOUT ROWID;";
const ROOT_REVISION_TRIGGERS: &str = "
CREATE TRIGGER space_root_inserted AFTER INSERT ON space_roots
BEGIN
    UPDATE spaces SET root_revision = root_revision + 1 WHERE id = NEW.space_id;
END;
CREATE TRIGGER space_root_removed AFTER DELETE ON space_roots
BEGIN
    UPDATE spaces SET root_revision = root_revision + 1 WHERE id = OLD.space_id;
END;
";

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Sql(rusqlite::Error),
    Anchor(serde_json::Error),
    UnsupportedSchema(i64),
    Invalid(&'static str),
    RootNotAuthorized,
    SourceChanged,
    NotesIdConflict,
    RequestConflict,
    SearchExpired,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(out),
            Self::Sql(error) => error.fmt(out),
            Self::Anchor(error) => error.fmt(out),
            Self::UnsupportedSchema(version) => {
                write!(out, "Unsupported knowledge schema {version}")
            }
            Self::Invalid(message) => out.write_str(message),
            Self::RootNotAuthorized => out.write_str("Source root is not authorized in this space"),
            Self::SourceChanged => out.write_str("A different source occupies the saved path"),
            Self::NotesIdConflict => {
                out.write_str("The Notes document ID conflicts with a saved source")
            }
            Self::RequestConflict => {
                out.write_str("Capture request ID was already used for a different excerpt")
            }
            Self::SearchExpired => out.write_str("Saved excerpt search changed; search again"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Anchor(error)
    }
}

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpaceId(i64);

impl SpaceId {
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    pub const fn from_raw(id: i64) -> Self {
        Self(id)
    }
}

#[cfg(feature = "semantic-index")]
impl SpaceId {
    pub(crate) fn cache_key(self) -> [u8; 8] {
        self.0.to_le_bytes()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CollectionId(i64);

impl CollectionId {
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    pub const fn from_raw(id: i64) -> Self {
        Self(id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VersionId(i64);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReadingState {
    #[default]
    Inbox,
    Reading,
    Organized,
}

impl ReadingState {
    fn from_sql(value: i64) -> rusqlite::Result<Self> {
        match value {
            0 => Ok(Self::Inbox),
            1 => Ok(Self::Reading),
            2 => Ok(Self::Organized),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Document {
    pub id: String,
    pub notes_id: Option<String>,
    pub path: PathBuf,
    pub state: ReadingState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceVersion {
    pub document_id: String,
    pub fingerprint: Vec<u8>,
    pub captured_path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Root {
    pub path: PathBuf,
    pub identity: Vec<u8>,
}

/// File evidence collected under an authorized root. Path and inode without
/// additional continuity evidence are insufficient to establish a new version.
pub struct FileObservation<'a> {
    pub root_path: &'a Path,
    pub root_identity: &'a [u8],
    pub relative_path: &'a Path,
    pub source_identity: &'a [u8],
    pub version_fingerprint: &'a [u8],
    pub notes_id: Option<&'a str>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExcerptRecord<Anchor> {
    pub id: String,
    pub version: VersionId,
    pub anchor: Anchor,
    pub comment: String,
}

pub type Excerpt = ExcerptRecord<TextAnchor>;
pub type PdfExcerpt = ExcerptRecord<PdfAnchor>;
#[cfg(feature = "image-reader")]
pub type ImageExcerpt = ExcerptRecord<ImageAnchor>;
#[cfg(feature = "media-reader")]
pub type MediaExcerpt = ExcerptRecord<MediaAnchor>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SavedExcerpt {
    Text(Excerpt),
    Pdf(PdfExcerpt),
    #[cfg(feature = "image-reader")]
    Image(ImageExcerpt),
    #[cfg(feature = "media-reader")]
    Media(MediaExcerpt),
}

impl SavedExcerpt {
    pub fn id(&self) -> &str {
        match self {
            Self::Text(excerpt) => &excerpt.id,
            Self::Pdf(excerpt) => &excerpt.id,
            #[cfg(feature = "image-reader")]
            Self::Image(excerpt) => &excerpt.id,
            #[cfg(feature = "media-reader")]
            Self::Media(excerpt) => &excerpt.id,
        }
    }

    pub fn version(&self) -> VersionId {
        match self {
            Self::Text(excerpt) => excerpt.version,
            Self::Pdf(excerpt) => excerpt.version,
            #[cfg(feature = "image-reader")]
            Self::Image(excerpt) => excerpt.version,
            #[cfg(feature = "media-reader")]
            Self::Media(excerpt) => excerpt.version,
        }
    }

    /// Text selected by an excerpt. Image and media selections have no text quote.
    pub fn quote(&self) -> &str {
        match self {
            Self::Text(excerpt) => excerpt.anchor.quote(),
            Self::Pdf(excerpt) => excerpt.anchor.quote(),
            #[cfg(feature = "image-reader")]
            Self::Image(_) => "",
            #[cfg(feature = "media-reader")]
            Self::Media(_) => "",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocatedExcerpt {
    pub space: SpaceId,
    pub document: String,
    pub path: PathBuf,
    pub excerpt: SavedExcerpt,
}

#[cfg(feature = "text-index")]
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ReferenceTargets {
    pub notes_id: Option<String>,
    pub excerpts: Vec<String>,
}

pub struct Store(Connection);

mod rename;
pub(crate) use rename::RenameBinding;

mod source_edit;
mod source_move;
pub use source_move::SourceMove;

mod draft;

mod export;
pub use export::{ExportSummary, NotebookExportSummary, export_notebook};

mod search_metadata;
pub use search_metadata::{SearchMetadataBinding, SearchMetadataFilter, SearchMetadataPredicate};

mod excerpt_search;
#[cfg(feature = "text-index")]
pub(crate) use excerpt_search::preview as search_preview;
pub use excerpt_search::{
    ExcerptSearchCursor, ExcerptSearchHit, ExcerptSearchKind, ExcerptSearchPage,
};

mod tags;
pub use tags::normalize_search_tag;

mod smart_collections;
pub use smart_collections::SmartCollection;

mod source_marks;
pub use source_marks::{AssetLabel, SourceMark, SourceMarkPatch};

mod source_views;
pub use source_views::SourceView;

mod ai_threads;
pub use ai_threads::{AiCitationRecord, AiMessage, AiScopeKind, AiThread, AiThreadId};
mod batch_sources;
mod remote_marks;
mod remote_sources;
pub use remote_marks::{
    AssetMark, AssetMarkTarget, RemoteMark, RemoteMarkTarget, remote_mark_within,
};

mod recent_sources;
pub use recent_sources::{RecentSource, recent_source_time};

#[cfg(feature = "web-links")]
mod web_links;
#[cfg(feature = "web-links")]
pub use web_links::WebLink;

#[cfg(feature = "text-index")]
mod refresh_jobs;
#[cfg(feature = "text-index")]
pub use refresh_jobs::IndexRefreshJob;

impl Store {
    pub fn from_environment() -> Result<Self> {
        Self::at(&profile_directory_from_environment()?)
    }

    /// Identify the current private profile for same-session request routing.
    /// Explicit callers can initialize the directory before a store is opened.
    pub fn profile_witness_from_environment() -> Result<(u64, u64)> {
        let metadata = private_profile_directory(&profile_directory_from_environment()?)?;
        Ok((metadata.dev(), metadata.ino()))
    }

    pub fn at(directory: &Path) -> Result<Self> {
        private_profile_directory(directory)?;
        let path = directory.join("knowledge.sqlite");
        let file = database_options().create(true).mode(0o600).open(&path)?;
        Self::open_private_database(&path, file, false)?.ok_or(StoreError::SourceChanged)
    }

    /// Access a profile from a Files operation that did not opt into Knowledge.
    pub fn existing_from_environment() -> Result<Option<Self>> {
        Self::open_existing(&profile_directory_from_environment()?)
    }

    fn open_existing(directory: &Path) -> Result<Option<Self>> {
        match check_private_profile_directory(directory) {
            Ok(_) => {}
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        let path = directory.join("knowledge.sqlite");
        let file = match database_options().open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Self::open_private_database(&path, file, true)
    }

    fn open_private_database(path: &Path, file: fs::File, existing: bool) -> Result<Option<Self>> {
        let owner = unsafe { libc::geteuid() };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != owner
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(StoreError::Invalid("Knowledge database must be private"));
        }
        if existing && metadata.len() == 0 {
            return Ok(None);
        }
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        if existing {
            let application = connection
                .pragma_query_value(None, "application_id", |row| row.get::<_, i64>(0))?;
            if application != APPLICATION_ID {
                return Err(StoreError::Invalid("File is not a JWM knowledge database"));
            }
        }
        Self::initialize(connection).map(Some)
    }

    fn initialize(mut connection: Connection) -> Result<Self> {
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = tx.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
        let application =
            tx.pragma_query_value(None, "application_id", |row| row.get::<_, i64>(0))?;
        match (application, version) {
            (0, 0) => {
                tx.execute_batch(include_str!("store.sql"))?;
                tx.execute_batch(EXCERPTS_SCHEMA)?;
                tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            }
            (APPLICATION_ID, 1..=SCHEMA_VERSION) => {
                if version == 1 {
                    tx.execute_batch(
                        "ALTER TABLE excerpts ADD COLUMN anchor_kind TEXT NOT NULL DEFAULT 'text'
                         CHECK (anchor_kind IN ('text', 'pdf-page'));",
                    )?;
                }
                if version <= 2 {
                    tx.execute_batch(
                        "ALTER TABLE spaces ADD COLUMN root_revision INTEGER NOT NULL DEFAULT 0
                         CHECK (root_revision >= 0);",
                    )?;
                }
                if version < 6 {
                    // Preserve insertion order as well as immutable excerpt IDs.
                    tx.execute_batch(
                        "DROP INDEX excerpts_space_version;
                         ALTER TABLE excerpts RENAME TO previous_excerpts;",
                    )?;
                    tx.execute_batch(EXCERPTS_SCHEMA)?;
                    tx.execute_batch(
                        "INSERT INTO excerpts(rowid, id, space_id, version_id, anchor_json, comment, anchor_kind)
                         SELECT rowid, id, space_id, version_id, anchor_json, comment, anchor_kind
                         FROM previous_excerpts;
                         DROP TABLE previous_excerpts;",
                    )?;
                }
            }
            (APPLICATION_ID, _) => return Err(StoreError::UnsupportedSchema(version)),
            _ => return Err(StoreError::Invalid("File is not a JWM knowledge database")),
        }
        if version < 3 {
            tx.execute_batch(ROOT_REVISION_TRIGGERS)?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("index-refresh-jobs.sql"))?;
        }
        if version < 7 {
            tx.execute_batch(search_metadata::SCHEMA_V7)?;
        }
        if version < 8 {
            tx.execute_batch(tags::SCHEMA_V8)?;
        }
        if version < 9 {
            tx.execute_batch(excerpt_search::SCHEMA_V9)?;
        }
        if version < 10 {
            tx.execute_batch(smart_collections::SCHEMA_V10)?;
        }
        if version < 11 {
            tx.execute_batch(WEB_LINKS_SCHEMA)?;
        }
        if version < 12 {
            tx.execute_batch(draft::SCHEMA_V12)?;
        }
        if version < 13 {
            tx.execute_batch(source_marks::SCHEMA_V13)?;
            tx.execute_batch(source_views::SCHEMA_V13)?;
            tx.execute_batch(remote_sources::SCHEMA_V13)?;
        }
        if version < 14 {
            tx.execute_batch(recent_sources::SCHEMA_V14)?;
        }
        if version < 15 {
            tx.execute_batch(remote_marks::SCHEMA_V15)?;
        }
        if version < 16 {
            tx.execute_batch(remote_sources::SCHEMA_V16)?;
        }
        if version < 17 {
            tx.execute_batch(ai_threads::SCHEMA_V17)?;
        }
        if version < SCHEMA_VERSION {
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        tx.commit()?;
        Ok(Self(connection))
    }

    pub fn create_space(&self, name: &str) -> Result<SpaceId> {
        let name = label(name)?;
        self.0.execute(
            "INSERT INTO spaces(name) VALUES (?) ON CONFLICT DO NOTHING",
            [name],
        )?;
        Ok(self
            .0
            .query_row("SELECT id FROM spaces WHERE name = ?", [name], |row| {
                row.get(0).map(SpaceId)
            })?)
    }

    pub fn spaces(&self) -> Result<Vec<(SpaceId, String)>> {
        let mut query = self
            .0
            .prepare("SELECT id, name FROM spaces ORDER BY name, id")?;
        let rows = query.query_map([], |row| Ok((SpaceId(row.get(0)?), row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Rename an existing knowledge space; fails cleanly if the target name is taken.
    pub fn rename_space(&self, space: SpaceId, name: &str) -> Result<bool> {
        let name = label(name)?;
        let changed = self.0.execute(
            "UPDATE spaces SET name = ? WHERE id = ?",
            params![name, space.0],
        )?;
        Ok(changed > 0)
    }

    /// Delete a knowledge space and its space-scoped memberships, excerpts, tags, and AI threads.
    pub fn delete_space(&mut self, space: SpaceId) -> Result<bool> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM memberships WHERE space_id = ?", [space.0])?;
        tx.execute("DELETE FROM collections WHERE space_id = ?", [space.0])?;
        tx.execute("DELETE FROM excerpts WHERE space_id = ?", [space.0])?;
        tx.execute("DELETE FROM note_creations WHERE space_id = ?", [space.0])?;
        tx.execute("DELETE FROM space_documents WHERE space_id = ?", [space.0])?;
        tx.execute("DELETE FROM space_roots WHERE space_id = ?", [space.0])?;
        let changed = tx.execute("DELETE FROM spaces WHERE id = ?", [space.0])?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn create_collection(&self, space: SpaceId, name: &str) -> Result<CollectionId> {
        let name = label(name)?;
        self.0.execute(
            "INSERT INTO collections(space_id, name) VALUES (?, ?) ON CONFLICT DO NOTHING",
            params![space.0, name],
        )?;
        Ok(self.0.query_row(
            "SELECT id FROM collections WHERE space_id = ? AND name = ?",
            params![space.0, name],
            |row| row.get(0).map(CollectionId),
        )?)
    }

    /// Rename a collection inside `space`.
    pub fn rename_collection(
        &self,
        space: SpaceId,
        collection: CollectionId,
        name: &str,
    ) -> Result<bool> {
        let name = label(name)?;
        let changed = self.0.execute(
            "UPDATE collections SET name = ? WHERE id = ? AND space_id = ?",
            params![name, collection.0, space.0],
        )?;
        Ok(changed > 0)
    }

    /// Delete a collection inside `space` (collected documents remain in the space).
    pub fn delete_collection(&mut self, space: SpaceId, collection: CollectionId) -> Result<bool> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM memberships WHERE space_id = ? AND collection_id = ?",
            params![space.0, collection.0],
        )?;
        let changed = tx.execute(
            "DELETE FROM collections WHERE id = ? AND space_id = ?",
            params![collection.0, space.0],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Return all tags used in `space` (saved document tags + authored Markdown tags)
    /// sorted by descending document count then alphabetically.
    pub fn space_tag_counts(&self, space: SpaceId) -> Result<Vec<(String, usize)>> {
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        let mut stmt = self.0.prepare(
            "SELECT tag, COUNT(DISTINCT document_id)
             FROM document_tags
             WHERE space_id = ?
             GROUP BY tag",
        )?;
        let rows = stmt.query_map([space.0], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)? as usize))
        })?;
        for row in rows {
            let (tag, count) = row?;
            *counts.entry(tag).or_insert(0) += count;
        }
        // Also collect authored tags from collected Markdown notes (bounded)
        if let Ok(docs) = self.documents(space, None) {
            for doc in docs.into_iter().take(512) {
                if !doc.path.extension().is_some_and(|e| {
                    e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown")
                }) {
                    continue;
                }
                if let Ok(meta) = fs::metadata(&doc.path)
                    && meta.is_file()
                    && meta.len() <= 512 * 1024
                    && let Ok(text) = fs::read_to_string(&doc.path)
                {
                    for tag in jwm_markdown::metadata::tags(&text) {
                        *counts.entry(tag).or_insert(0) += 1;
                    }
                }
            }
        }
        let mut list: Vec<(String, usize)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(list)
    }

    pub fn collections(&self, space: SpaceId) -> Result<Vec<(CollectionId, String)>> {
        let mut query = self
            .0
            .prepare("SELECT id, name FROM collections WHERE space_id = ? ORDER BY name, id")?;
        let rows = query.query_map([space.0], |row| {
            Ok((CollectionId(row.get(0)?), row.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Associate a root observation with a space following an explicit user action.
    pub fn allow_root(&mut self, space: SpaceId, path: &Path, identity: &[u8]) -> Result<()> {
        let path = absolute_path(path)?;
        if identity.is_empty() {
            return Err(StoreError::Invalid("Missing root identity"));
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let already_granted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM space_roots sr JOIN roots r ON r.id=sr.root_id
             WHERE sr.space_id=? AND r.path=?)",
            params![space.0, path],
            |row| row.get(0),
        )?;
        ensure_source_slot(&tx, space, already_granted)?;
        tx.execute(
            "INSERT INTO roots(path, identity) VALUES (?, ?) ON CONFLICT DO NOTHING",
            params![path, identity],
        )?;
        tx.execute(
            "DELETE FROM space_roots WHERE space_id = ? AND root_id IN
             (SELECT id FROM roots WHERE path = ? AND identity <> ?)",
            params![space.0, path, identity],
        )?;
        tx.execute(
            "INSERT INTO space_roots(space_id, root_id) SELECT ?, id FROM roots
             WHERE path = ? AND identity = ? ON CONFLICT DO NOTHING",
            params![space.0, path, identity],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn revoke_root(&self, space: SpaceId, path: &Path) -> Result<()> {
        let path = absolute_path(path)?;
        self.0.execute(
            "DELETE FROM space_roots WHERE space_id = ? AND root_id IN
             (SELECT id FROM roots WHERE path = ?)",
            params![space.0, path],
        )?;
        Ok(())
    }

    pub fn roots(&self, space: SpaceId) -> Result<Vec<Root>> {
        self.root_authorization(space).map(|(_, roots)| roots)
    }

    /// Read the authorization revision and roots together from one committed view.
    pub(crate) fn root_authorization(&self, space: SpaceId) -> Result<(i64, Vec<Root>)> {
        let mut query = self.0.prepare(
            "SELECT spaces.root_revision, roots.path, roots.identity FROM spaces
             LEFT JOIN space_roots ON space_roots.space_id = spaces.id
             LEFT JOIN roots ON roots.id = space_roots.root_id
             WHERE spaces.id = ? ORDER BY roots.path",
        )?;
        let mut rows = query.query([space.0])?;
        let mut revision = 0;
        let mut roots = Vec::new();
        while let Some(row) = rows.next()? {
            revision = row.get(0)?;
            if let Some(path) = row.get::<_, Option<Vec<u8>>>(1)? {
                roots.push(Root {
                    path: decode_path(path),
                    identity: row.get(2)?,
                });
            }
        }
        Ok((revision, roots))
    }

    /// Register the verified source and its immutable version in one transaction.
    /// The caller can retry an observation without duplicating its records.
    pub fn register_file(
        &mut self,
        space: SpaceId,
        observation: FileObservation<'_>,
    ) -> Result<(String, VersionId)> {
        self.observe_file(space, None, None, observation)
    }

    /// Register the source and add it to a collection in a single transaction.
    pub fn register_file_in_collection(
        &mut self,
        space: SpaceId,
        collection: CollectionId,
        observation: FileObservation<'_>,
    ) -> Result<(String, VersionId)> {
        self.observe_file(space, None, Some(collection), observation)
    }

    /// Record a version of an existing document if its membership and binding
    /// still match the observations that led the caller to read it.
    pub fn register_document_version(
        &mut self,
        space: SpaceId,
        document: &str,
        observation: FileObservation<'_>,
    ) -> Result<VersionId> {
        self.observe_file(space, Some(document), None, observation)
            .map(|(_, version)| version)
    }

    fn observe_file(
        &mut self,
        space: SpaceId,
        expected_document: Option<&str>,
        collection: Option<CollectionId>,
        observation: FileObservation<'_>,
    ) -> Result<(String, VersionId)> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let registered =
            Self::observe_file_in(&tx, space, expected_document, collection, observation)?;
        tx.commit()?;
        Ok(registered)
    }

    fn observe_file_in(
        tx: &Connection,
        space: SpaceId,
        expected_document: Option<&str>,
        collection: Option<CollectionId>,
        observation: FileObservation<'_>,
    ) -> Result<(String, VersionId)> {
        let root = absolute_path(observation.root_path)?;
        let relative = observation.relative_path.as_os_str().as_bytes();
        if !normal_components(relative)
            || observation.source_identity.is_empty()
            || observation.version_fingerprint.is_empty()
            || observation.notes_id.is_some_and(|id| !valid_id(id))
        {
            return Err(StoreError::Invalid("Invalid local source observation"));
        }
        let path = observation.root_path.join(observation.relative_path);
        let path = path.as_os_str().as_bytes();
        let authorized = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM roots JOIN space_roots ON roots.id = root_id
             WHERE space_id = ? AND path = ? AND identity = ?)",
            params![space.0, root, observation.root_identity],
            |row| row.get::<_, bool>(0),
        )?;
        if !authorized {
            return Err(StoreError::RootNotAuthorized);
        }
        let existing = tx
            .query_row(
                "SELECT id, notes_id, source_identity FROM documents WHERE current_path = ?",
                [path],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                    ))
                },
            )
            .optional()?;
        if let Some(expected) = expected_document {
            if existing.as_ref().is_none_or(|(id, _, _)| id != expected) {
                return Err(StoreError::SourceChanged);
            }
            let member: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM space_documents WHERE space_id = ? AND document_id = ?)",
                params![space.0, expected],
                |row| row.get(0),
            )?;
            if !member {
                return Err(StoreError::Invalid("Document is not in this space"));
            }
        }
        if existing
            .as_ref()
            .is_some_and(|(_, _, identity)| identity != observation.source_identity)
        {
            return Err(StoreError::SourceChanged);
        }
        if existing.as_ref().is_some_and(|(_, saved, _)| {
            saved
                .as_deref()
                .is_some_and(|saved| Some(saved) != observation.notes_id)
        }) {
            return Err(StoreError::NotesIdConflict);
        }
        if let Some(notes_id) = observation.notes_id {
            let owner = tx
                .query_row(
                    "SELECT id FROM documents WHERE id = ?1 OR notes_id = ?1",
                    [notes_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if owner.is_some_and(|owner| existing.as_ref().is_none_or(|(id, _, _)| id != &owner)) {
                return Err(StoreError::NotesIdConflict);
            }
        }
        let document = if let Some((id, _, _)) = existing {
            tx.execute(
                "UPDATE documents SET notes_id = ? WHERE id = ? AND notes_id IS NULL",
                params![observation.notes_id, id],
            )?;
            id
        } else {
            tx.query_row(
                "INSERT INTO documents(id, notes_id, current_path, source_identity)
                 VALUES (COALESCE(?1, lower(hex(randomblob(16)))), ?1, ?2, ?3) RETURNING id",
                params![observation.notes_id, path, observation.source_identity],
                |row| row.get::<_, String>(0),
            )?
        };
        tx.execute(
            "INSERT INTO space_documents(space_id, document_id) VALUES (?, ?) ON CONFLICT DO NOTHING",
            params![space.0, document],
        )?;
        if let Some(collection) = collection {
            tx.execute(ADD_MEMBERSHIP, params![space.0, collection.0, document])?;
        }
        tx.execute(
            "INSERT INTO versions(document_id, fingerprint, captured_path) VALUES (?, ?, ?)
             ON CONFLICT DO NOTHING",
            params![document, observation.version_fingerprint, path],
        )?;
        let version = tx.query_row(
            "SELECT id FROM versions WHERE document_id = ? AND fingerprint = ? AND captured_path = ?",
            params![document, observation.version_fingerprint, path],
            |row| row.get(0).map(VersionId),
        )?;
        Ok((document, version))
    }

    pub fn set_membership(
        &self,
        space: SpaceId,
        collection: CollectionId,
        document: &str,
        member: bool,
    ) -> Result<()> {
        let sql = if member {
            ADD_MEMBERSHIP
        } else {
            "DELETE FROM memberships WHERE space_id = ? AND collection_id = ? AND document_id = ?"
        };
        self.0
            .execute(sql, params![space.0, collection.0, document])?;
        Ok(())
    }

    pub fn is_collection_member(
        &self,
        space: SpaceId,
        collection: CollectionId,
        document: &str,
    ) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM memberships
             WHERE space_id=? AND collection_id=? AND document_id=?)",
            params![space.0, collection.0, document],
            |row| row.get(0),
        )?)
    }

    pub fn remove_document(&self, space: SpaceId, document: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM space_documents WHERE space_id = ? AND document_id = ?",
            params![space.0, document],
        )?;
        Ok(())
    }

    pub fn set_reading_state(
        &self,
        space: SpaceId,
        document: &str,
        state: ReadingState,
    ) -> Result<()> {
        let changed = self.0.execute(
            "UPDATE space_documents SET reading_state = ? WHERE space_id = ? AND document_id = ?",
            params![state as i64, space.0, document],
        )?;
        if changed != 1 {
            return Err(StoreError::Invalid("Document is not in this space"));
        }
        Ok(())
    }

    pub fn documents(
        &self,
        space: SpaceId,
        collection: Option<CollectionId>,
    ) -> Result<Vec<Document>> {
        let mut query = self.0.prepare(
            "SELECT d.id, d.notes_id, d.current_path, sd.reading_state
             FROM space_documents sd JOIN documents d ON d.id = sd.document_id
             WHERE sd.space_id = ?1 AND (?2 IS NULL OR EXISTS (
                 SELECT 1 FROM memberships m WHERE m.space_id = sd.space_id
                 AND m.document_id = d.id AND m.collection_id = ?2))
             ORDER BY d.current_path",
        )?;
        let rows = query.query_map(params![space.0, collection.map(|id| id.0)], |row| {
            Ok(Document {
                id: row.get(0)?,
                notes_id: row.get(1)?,
                path: decode_path(row.get(2)?),
                state: ReadingState::from_sql(row.get(3)?)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn version(&self, version: VersionId) -> Result<Option<SourceVersion>> {
        Ok(self
            .0
            .query_row(
                "SELECT document_id, fingerprint, captured_path FROM versions WHERE id = ?",
                [version.0],
                |row| {
                    Ok(SourceVersion {
                        document_id: row.get(0)?,
                        fingerprint: row.get(1)?,
                        captured_path: decode_path(row.get(2)?),
                    })
                },
            )
            .optional()?)
    }

    #[cfg(any(feature = "image-reader", feature = "media-reader"))]
    pub(crate) fn unique_registered_path(&self, path: &Path) -> Result<Option<(SpaceId, String)>> {
        let mut statement = self.0.prepare(
            "SELECT sd.space_id, d.id FROM documents d JOIN space_documents sd ON sd.document_id=d.id
             WHERE d.current_path=?1 LIMIT 2",
        )?;
        let mut rows = statement.query([absolute_path(path)?])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let first = (SpaceId(row.get(0)?), row.get(1)?);
        if rows.next()?.is_some() {
            return Err(StoreError::Invalid(
                "Source belongs to multiple Knowledge spaces",
            ));
        }
        Ok(Some(first))
    }

    #[cfg(any(feature = "image-reader", feature = "media-reader"))]
    pub(crate) fn recorded_capture_version(
        &self,
        document: &str,
        path: &Path,
        fingerprint: &[u8],
    ) -> Result<Option<VersionId>> {
        Ok(self.0.query_row(
            "SELECT id FROM versions WHERE document_id=?1 AND captured_path=?2 AND fingerprint=?3",
            params![document, absolute_path(path)?, fingerprint],
            |row| row.get(0).map(VersionId),
        ).optional()?)
    }

    /// Return the registered path and source identity for a document in this space.
    pub fn document_binding(
        &self,
        space: SpaceId,
        document: &str,
    ) -> Result<Option<(PathBuf, Vec<u8>)>> {
        read_document_binding(&self.0, space, document)
    }

    /// Capture once per caller-supplied request ID, including across restarts.
    pub fn capture(&mut self, space: SpaceId, excerpt: &Excerpt) -> Result<()> {
        self.capture_record(
            space,
            excerpt,
            "text",
            excerpt.anchor.is_valid() && excerpt.anchor.code().is_none(),
            None,
        )
    }

    pub(crate) fn capture_code(
        &mut self,
        space: SpaceId,
        excerpt: &Excerpt,
        root_revision: i64,
    ) -> Result<()> {
        self.capture_record(
            space,
            excerpt,
            "text",
            excerpt.anchor.is_valid() && excerpt.anchor.code().is_some(),
            Some(root_revision),
        )
    }

    /// Capture page-local PDF evidence with the same idempotency as text excerpts.
    pub fn capture_pdf(&mut self, space: SpaceId, excerpt: &PdfExcerpt) -> Result<()> {
        self.capture_record(space, excerpt, "pdf-page", excerpt.anchor.is_valid(), None)
    }

    /// Capture an image selection with the same idempotency as text excerpts.
    #[cfg(feature = "image-reader")]
    pub fn capture_image(&mut self, space: SpaceId, excerpt: &ImageExcerpt) -> Result<()> {
        self.capture_record(
            space,
            excerpt,
            "image-region",
            excerpt.anchor.is_valid(),
            None,
        )
    }

    /// Capture a media point or range with the same idempotency as text excerpts.
    #[cfg(feature = "media-reader")]
    pub fn capture_media(&mut self, space: SpaceId, excerpt: &MediaExcerpt) -> Result<()> {
        self.capture_record(
            space,
            excerpt,
            "media-time",
            excerpt.anchor.is_valid(),
            None,
        )
    }

    #[cfg(feature = "image-reader")]
    pub(crate) fn capture_image_authorized(
        &mut self,
        space: SpaceId,
        excerpt: &ImageExcerpt,
        root_revision: i64,
    ) -> Result<()> {
        self.capture_record(
            space,
            excerpt,
            "image-region",
            excerpt.anchor.is_valid(),
            Some(root_revision),
        )
    }

    /// Commit against the root authorization observed before checking the
    /// source, including an ABA detach and reattach of the same root.
    #[cfg(feature = "media-reader")]
    pub(crate) fn capture_media_authorized(
        &mut self,
        space: SpaceId,
        excerpt: &MediaExcerpt,
        root_revision: i64,
    ) -> Result<()> {
        self.capture_record(
            space,
            excerpt,
            "media-time",
            excerpt.anchor.is_valid(),
            Some(root_revision),
        )
    }

    fn capture_record<A: Serialize + DeserializeOwned + PartialEq>(
        &mut self,
        space: SpaceId,
        excerpt: &ExcerptRecord<A>,
        kind: &str,
        valid: bool,
        root_revision: Option<i64>,
    ) -> Result<()> {
        if !valid_id(&excerpt.id) {
            return Err(StoreError::Invalid("Invalid capture request ID"));
        }
        if !valid {
            return Err(StoreError::Invalid("Invalid capture anchor"));
        }
        let anchor = serde_json::to_string(&excerpt.anchor)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(revision) = root_revision
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM spaces WHERE id=? AND root_revision=?)",
                params![space.0, revision],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(StoreError::RootNotAuthorized);
        }
        let previous = tx
            .query_row(
                "SELECT space_id, version_id, anchor_json, comment, anchor_kind FROM excerpts WHERE id = ?",
                [&excerpt.id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        if let Some((saved_space, saved_version, saved_anchor, saved_comment, saved_kind)) =
            previous
        {
            if saved_space != space.0
                || saved_version != excerpt.version.0
                || saved_kind != kind
                || serde_json::from_str::<A>(&saved_anchor)? != excerpt.anchor
                || saved_comment != excerpt.comment
            {
                return Err(StoreError::RequestConflict);
            }
            return Ok(());
        }
        let inserted = tx.execute(
            "INSERT INTO excerpts(id, space_id, version_id, anchor_json, comment, anchor_kind)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 FROM versions v JOIN space_documents sd
             ON sd.document_id = v.document_id WHERE v.id = ?3 AND sd.space_id = ?2",
            params![
                excerpt.id,
                space.0,
                excerpt.version.0,
                anchor,
                excerpt.comment,
                kind
            ],
        )?;
        if inserted != 1 {
            return Err(StoreError::Invalid("Capture source is not in this space"));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn excerpts(&self, space: SpaceId, document: &str) -> Result<Vec<Excerpt>> {
        self.excerpt_records(space, document, "text")
    }

    /// Delete one captured version's excerpt while its owning document is
    /// currently a member of this space. Existing excerpt links then stop
    /// resolving. No source path is opened by this operation.
    pub fn delete_excerpt(
        &self,
        space: SpaceId,
        document: &str,
        id: &str,
        version: VersionId,
    ) -> Result<bool> {
        if !valid_id(id) {
            return Err(StoreError::Invalid("Invalid excerpt ID"));
        }
        Ok(self.0.execute(
            "DELETE FROM excerpts WHERE id=?1 AND space_id=?2 AND version_id=?3
             AND EXISTS (SELECT 1 FROM versions v JOIN space_documents sd
                         ON sd.document_id=v.document_id
                         WHERE v.id=?3 AND sd.space_id=?2 AND sd.document_id=?4)",
            params![id, space.0, version.0, document],
        )? == 1)
    }

    pub fn pdf_excerpts(&self, space: SpaceId, document: &str) -> Result<Vec<PdfExcerpt>> {
        self.excerpt_records(space, document, "pdf-page")
    }

    #[cfg(feature = "image-reader")]
    pub fn image_excerpts(&self, space: SpaceId, document: &str) -> Result<Vec<ImageExcerpt>> {
        self.excerpt_records(space, document, "image-region")
    }

    #[cfg(feature = "media-reader")]
    pub fn media_excerpts(&self, space: SpaceId, document: &str) -> Result<Vec<MediaExcerpt>> {
        self.excerpt_records(space, document, "media-time")
    }

    /// Resolve the saved excerpt and the current path of its owning membership.
    /// The caller still verifies source identity and version before using its anchor.
    pub fn locate_excerpt(&self, id: &str) -> Result<Option<LocatedExcerpt>> {
        if !valid_id(id) {
            return Err(StoreError::Invalid("Invalid excerpt ID"));
        }
        let Some((space, document, path, version, kind, anchor, comment)) = self
            .0
            .query_row(
                "SELECT e.space_id,d.id,d.current_path,e.version_id,e.anchor_kind,e.anchor_json,e.comment
                 FROM excerpts e
                 JOIN versions v ON v.id=e.version_id
                 JOIN documents d ON d.id=v.document_id
                 JOIN space_documents sd ON sd.space_id=e.space_id AND sd.document_id=d.id
                 WHERE e.id=?",
                [id],
                |row| {
                    Ok((
                        SpaceId(row.get(0)?),
                        row.get(1)?,
                        decode_path(row.get(2)?),
                        VersionId(row.get(3)?),
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        absolute_path(&path)?;
        let excerpt = match kind.as_str() {
            "text" => {
                let anchor: TextAnchor = serde_json::from_str(&anchor)?;
                if !anchor.is_valid() {
                    return Err(StoreError::Invalid("Invalid saved text anchor"));
                }
                SavedExcerpt::Text(Excerpt {
                    id: id.into(),
                    version,
                    anchor,
                    comment,
                })
            }
            "pdf-page" => {
                let anchor: PdfAnchor = serde_json::from_str(&anchor)?;
                if !anchor.is_valid() {
                    return Err(StoreError::Invalid("Invalid saved PDF anchor"));
                }
                SavedExcerpt::Pdf(PdfExcerpt {
                    id: id.into(),
                    version,
                    anchor,
                    comment,
                })
            }
            #[cfg(feature = "image-reader")]
            "image-region" => {
                let anchor: ImageAnchor = serde_json::from_str(&anchor)?;
                if !anchor.is_valid() {
                    return Err(StoreError::Invalid("Invalid saved image anchor"));
                }
                SavedExcerpt::Image(ImageExcerpt {
                    id: id.into(),
                    version,
                    anchor,
                    comment,
                })
            }
            #[cfg(not(feature = "image-reader"))]
            "image-region" => {
                return Err(StoreError::Invalid("This build cannot open image excerpts"));
            }
            #[cfg(feature = "media-reader")]
            "media-time" => {
                let anchor: MediaAnchor = serde_json::from_str(&anchor)?;
                if !anchor.is_valid() {
                    return Err(StoreError::Invalid("Invalid saved media anchor"));
                }
                SavedExcerpt::Media(MediaExcerpt {
                    id: id.into(),
                    version,
                    anchor,
                    comment,
                })
            }
            #[cfg(not(feature = "media-reader"))]
            "media-time" => {
                return Err(StoreError::Invalid("This build cannot open media excerpts"));
            }
            _ => return Err(StoreError::Invalid("Invalid saved anchor kind")),
        };
        Ok(Some(LocatedExcerpt {
            space,
            document,
            path,
            excerpt,
        }))
    }

    /// Resolve only the IDs available to a member of this space. The Notes
    /// ID is an alias and can differ from the knowledge document's ID.
    #[cfg(feature = "text-index")]
    pub(crate) fn reference_targets(
        &self,
        space: SpaceId,
        document: &str,
    ) -> Result<Option<ReferenceTargets>> {
        let tx = self.0.unchecked_transaction()?;
        let Some(notes_id) = tx
            .query_row(
                "SELECT d.notes_id FROM documents d JOIN space_documents sd ON sd.document_id=d.id
                 WHERE sd.space_id=? AND d.id=?",
                params![space.0, document],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let excerpts = tx
            .prepare(
                "SELECT e.id FROM versions v JOIN excerpts e ON e.version_id=v.id
                 WHERE e.space_id=? AND v.document_id=? ORDER BY e.id",
            )?
            .query_map(params![space.0, document], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        tx.commit()?;
        Ok(Some(ReferenceTargets { notes_id, excerpts }))
    }

    fn excerpt_records<A: DeserializeOwned>(
        &self,
        space: SpaceId,
        document: &str,
        kind: &str,
    ) -> Result<Vec<ExcerptRecord<A>>> {
        let mut query = self.0.prepare(
            "SELECT e.id, e.version_id, e.anchor_json, e.comment FROM excerpts e
             JOIN versions v ON v.id = e.version_id WHERE e.space_id = ? AND v.document_id = ?
             AND e.anchor_kind = ?
             ORDER BY e.rowid",
        )?;
        let rows = query.query_map(params![space.0, document, kind], |row| {
            Ok((
                row.get(0)?,
                VersionId(row.get(1)?),
                row.get::<_, String>(2)?,
                row.get(3)?,
            ))
        })?;
        rows.map(|row| {
            let (id, version, anchor, comment) = row?;
            Ok(ExcerptRecord {
                id,
                version,
                anchor: serde_json::from_str(&anchor)?,
                comment,
            })
        })
        .collect()
    }
}

fn read_document_binding(
    database: &Connection,
    space: SpaceId,
    document: &str,
) -> Result<Option<(PathBuf, Vec<u8>)>> {
    Ok(database
        .query_row(
            "SELECT d.current_path, d.source_identity FROM documents d JOIN space_documents sd
         ON sd.document_id = d.id WHERE sd.space_id = ? AND d.id = ?",
            params![space.0, document],
            |row| Ok((decode_path(row.get(0)?), row.get(1)?)),
        )
        .optional()?)
}

const ADD_MEMBERSHIP: &str = "INSERT INTO memberships(space_id, collection_id, document_id)
                            VALUES (?, ?, ?) ON CONFLICT DO NOTHING";

pub(crate) fn profile_directory_from_environment() -> Result<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".local/share"))
        })
        .ok_or(StoreError::Invalid("No absolute user data directory"))?;
    Ok(data.join("jwm/knowledge"))
}

fn private_profile_directory(directory: &Path) -> Result<fs::Metadata> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    check_private_profile_directory(directory)
}

fn check_private_profile_directory(directory: &Path) -> Result<fs::Metadata> {
    let owner = unsafe { libc::geteuid() };
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
        return Err(StoreError::Invalid("Knowledge directory must be private"));
    }
    Ok(metadata)
}

fn database_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options
}

fn label(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.contains('\0') {
        return Err(StoreError::Invalid("Invalid knowledge name"));
    }
    Ok(value)
}

fn normal_components(path: &[u8]) -> bool {
    !path.contains(&0)
        && path
            .split(|byte| *byte == b'/')
            .all(|part| !part.is_empty() && part != b"." && part != b"..")
}

fn ensure_source_slot(db: &Connection, space: SpaceId, already_granted: bool) -> Result<()> {
    if !already_granted
        && db.query_row(
            "SELECT (SELECT count(*) FROM space_roots WHERE space_id=?1) +
                (SELECT count(*) FROM remote_sources WHERE space_id=?1)",
            [space.0],
            |row| row.get::<_, u32>(0),
        )? >= 20
    {
        return Err(StoreError::Invalid(
            "A knowledge space can have up to 20 source directories",
        ));
    }
    Ok(())
}

#[cfg(test)]
fn insert_legacy_source(store: &Store, space: SpaceId, path: &Path, identity: &[u8]) {
    store
        .0
        .execute(
            "INSERT INTO roots(path, identity) VALUES (?, ?)",
            params![absolute_path(path).unwrap(), identity],
        )
        .unwrap();
    store
        .0
        .execute(
            "INSERT INTO space_roots(space_id,root_id) VALUES (?,?)",
            params![space.0, store.0.last_insert_rowid()],
        )
        .unwrap();
}

fn absolute_path(path: &Path) -> Result<&[u8]> {
    let path = path.as_os_str().as_bytes();
    if path == b"/" || path.strip_prefix(b"/").is_some_and(normal_components) {
        return Ok(path);
    }
    Err(StoreError::Invalid(
        "Invalid absolute knowledge source path",
    ))
}

fn decode_path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes))
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
