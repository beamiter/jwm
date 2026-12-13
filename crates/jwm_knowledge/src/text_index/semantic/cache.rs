use super::{Kind, MAX_CANDIDATES, SemanticCoverage, SemanticError, SemanticPart};
use crate::{
    store::SpaceId,
    text_index::{TextIndexError, check_active},
};
use jwm_file_core::Cancellation;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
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

const CHUNKS: &str = "(root INTEGER NOT NULL, relative BLOB NOT NULL, version BLOB NOT NULL,
    page INTEGER NOT NULL, start INTEGER NOT NULL, end INTEGER NOT NULL, vector BLOB NOT NULL,
    PRIMARY KEY (root,relative,page,start)) WITHOUT ROWID";
const PDF_WITNESSES: &str = "(root INTEGER NOT NULL, relative BLOB NOT NULL, version BLOB NOT NULL,
    page INTEGER NOT NULL, start INTEGER NOT NULL, end INTEGER NOT NULL, digest BLOB NOT NULL,
    PRIMARY KEY (root,relative,page,start)) WITHOUT ROWID";

pub(super) fn open(
    directory: &Path,
    space: SpaceId,
    write: bool,
) -> Result<Option<Connection>, SemanticError> {
    let uid = unsafe { libc::geteuid() };
    let directory = directory.join("semantic-v1");
    if write {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
    }
    match fs::symlink_metadata(&directory) {
        Ok(meta) if meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0 => {}
        Err(error) if !write && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Semantic cache directory must be private",
            )
            .into());
        }
    }
    let file = directory.join(format!(
        "{:016x}.sqlite",
        i64::from_le_bytes(space.cache_key())
    ));
    if write {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
        {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    match fs::symlink_metadata(&file) {
        Ok(meta)
            if meta.is_file()
                && meta.uid() == uid
                && meta.nlink() == 1
                && meta.mode() & 0o077 == 0 => {}
        Err(error) if !write && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Semantic cache must be a private regular file",
            )
            .into());
        }
    }
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(file, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.busy_timeout(Duration::from_secs(2))?;
    if write {
        db.execute_batch(&format!(
            "PRAGMA journal_mode=WAL;
             PRAGMA temp_store=FILE;
             PRAGMA max_page_count=131072;
             CREATE TABLE IF NOT EXISTS chunks {CHUNKS};
             CREATE TEMP TABLE next_chunks {CHUNKS};
             CREATE TABLE IF NOT EXISTS pdf_witnesses {PDF_WITNESSES};
             CREATE TEMP TABLE next_pdf_witnesses {PDF_WITNESSES};
             CREATE TABLE IF NOT EXISTS publication (
                 id INTEGER PRIMARY KEY CHECK(id=1), revision BLOB NOT NULL,
                 topology BLOB NOT NULL, model BLOB NOT NULL, indexed_roots INTEGER NOT NULL,
                 documents INTEGER NOT NULL, embedded INTEGER NOT NULL, chunks INTEGER NOT NULL,
                 partial INTEGER NOT NULL
             );"
        ))?;
    }
    Ok(Some(db))
}

pub(super) struct Publication {
    pub revision: [u8; 32],
    pub topology: [u8; 32],
    pub model: [u8; 32],
    pub coverage: SemanticCoverage,
}

impl Publication {
    pub fn read(db: &Connection) -> Result<Option<Self>, SemanticError> {
        Ok(db
            .query_row(
                "SELECT revision,topology,model,indexed_roots,documents,embedded,chunks,partial
             FROM publication WHERE id=1",
                [],
                |row| {
                    Ok(Self {
                        revision: row.get(0)?,
                        topology: row.get(1)?,
                        model: row.get(2)?,
                        coverage: SemanticCoverage {
                            model: String::new(),
                            indexed_roots: row.get::<_, u32>(3)? as usize,
                            documents: row.get::<_, u32>(4)? as usize,
                            embedded_documents: row.get::<_, u32>(5)? as usize,
                            chunks: row.get::<_, u32>(6)? as usize,
                            partial: row.get(7)?,
                        },
                    })
                },
            )
            .optional()?)
    }

    pub fn publish(&self, db: &Connection) -> Result<(), SemanticError> {
        db.execute_batch(
            "DELETE FROM chunks; INSERT INTO chunks SELECT * FROM next_chunks;
             DELETE FROM pdf_witnesses; INSERT INTO pdf_witnesses SELECT * FROM next_pdf_witnesses;",
        )?;
        db.execute(
            "INSERT OR REPLACE INTO publication VALUES (1,?,?,?,?,?,?,?,?)",
            params![
                self.revision,
                self.topology,
                self.model,
                self.coverage.indexed_roots as i64,
                self.coverage.documents as i64,
                self.coverage.embedded_documents as i64,
                self.coverage.chunks as i64,
                self.coverage.partial
            ],
        )?;
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct DocumentKey {
    pub root: usize,
    pub relative: PathBuf,
}

pub(super) struct Candidate {
    pub key: DocumentKey,
    pub version: [u8; 56],
    pub part: SemanticPart,
    pub pdf_digest: Option<[u8; 32]>,
    similarity: f64,
}

fn keep_best(
    results: &mut Vec<Candidate>,
    result: Candidate,
    admit: &mut impl FnMut(&Candidate) -> Result<bool, TextIndexError>,
) -> Result<(), SemanticError> {
    let index = results
        .binary_search_by(|previous| {
            result
                .similarity
                .total_cmp(&previous.similarity)
                .then_with(|| previous.key.cmp(&result.key))
        })
        .unwrap_or_else(|index| index);
    // The queue holds only eligible results. A candidate already below the
    // cutoff cannot affect its order, so skip its metadata and source checks.
    if index < MAX_CANDIDATES && admit(&result)? {
        if results.len() == MAX_CANDIDATES {
            results.pop();
        }
        results.insert(index, result);
    }
    Ok(())
}

pub(super) fn nearest(
    db: &Connection,
    query: &[f32],
    kind: Option<Kind>,
    retained: bool,
    cancel: &Cancellation,
    mut admit: impl FnMut(&Candidate) -> Result<bool, TextIndexError>,
) -> Result<Vec<Candidate>, SemanticError> {
    let has_pdf_witnesses = retained && db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type='table' AND name='pdf_witnesses')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let sql = if has_pdf_witnesses {
        "SELECT c.root,c.relative,c.version,c.page,c.start,c.end,c.vector,p.digest
         FROM chunks c LEFT JOIN pdf_witnesses p
           ON p.root=c.root AND p.relative=c.relative AND p.page=c.page AND p.start=c.start
          AND p.version=c.version AND p.end=c.end
         ORDER BY c.root,c.relative,c.page,c.start"
    } else {
        "SELECT root,relative,version,page,start,end,vector,NULL
         FROM chunks ORDER BY root,relative,page,start"
    };
    let mut statement = db.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut candidates = Vec::new();
    let mut best: Option<Candidate> = None;
    let mut document: Option<(DocumentKey, [u8; 56], bool)> = None;
    while let Some(row) = rows.next()? {
        check_active(cancel)?;
        let root = row.get::<_, u32>(0)? as usize;
        let relative = row
            .get_ref(1)?
            .as_blob()
            .map_err(|_| SemanticError::InvalidCache)?;
        if document.as_ref().is_none_or(|(key, _, _)| {
            key.root != root || key.relative.as_os_str().as_bytes() != relative
        }) {
            if let Some(previous) = best.take() {
                keep_best(&mut candidates, previous, &mut admit)?;
            }
            let key = DocumentKey {
                root,
                relative: PathBuf::from(OsString::from_vec(relative.to_vec())),
            };
            let version = row.get(2)?;
            let allowed =
                kind.is_none_or(|kind| Kind::of_research_path(&key.relative) == Some(kind));
            document = Some((key, version, allowed));
        }
        let Some((key, version, true)) = document.as_ref() else {
            continue;
        };
        let bytes = row
            .get_ref(6)?
            .as_blob()
            .map_err(|_| SemanticError::InvalidCache)?;
        if bytes.len() != size_of_val(query) {
            return Err(SemanticError::InvalidCache);
        }
        let (values, _) = bytes.as_chunks();
        let similarity = values
            .iter()
            .zip(query)
            .map(|(value, query)| f64::from(f32::from_le_bytes(*value)) * f64::from(*query))
            .sum::<f64>();
        if !similarity.is_finite() {
            return Err(SemanticError::InvalidCache);
        }
        if best
            .as_ref()
            .is_none_or(|previous| similarity > previous.similarity)
        {
            if row.get::<_, [u8; 56]>(2)? != *version {
                return Err(SemanticError::InvalidCache);
            }
            let page: u32 = row.get(3)?;
            let byte_range = row.get::<_, u32>(4)? as usize..row.get::<_, u32>(5)? as usize;
            best = Some(Candidate {
                key: key.clone(),
                version: *version,
                part: if page == 0 {
                    SemanticPart::Text { byte_range }
                } else {
                    SemanticPart::Pdf { page, byte_range }
                },
                pdf_digest: row.get(7)?,
                similarity,
            });
        }
    }
    if let Some(last) = best {
        keep_best(&mut candidates, last, &mut admit)?;
    }
    Ok(candidates)
}
