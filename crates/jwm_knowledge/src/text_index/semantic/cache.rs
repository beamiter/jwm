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
    ops::Range,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

const MAX_CACHED_VECTOR_SPACES: usize = 2;

#[derive(Clone, Copy, Eq, PartialEq)]
struct VectorCacheKey {
    revision: [u8; 32],
    topology: [u8; 32],
    model: [u8; 32],
    retained: bool,
    dims: usize,
}

struct CachedDoc {
    key: DocumentKey,
    version: [u8; 56],
    kind: Option<Kind>,
    chunk_range: Range<usize>,
}

struct CachedChunk {
    page: u32,
    start: usize,
    end: usize,
    pdf_digest: Option<[u8; 32]>,
}

struct CachedVectorSpace {
    key: VectorCacheKey,
    docs: Vec<CachedDoc>,
    chunks: Vec<CachedChunk>,
    vectors: Vec<f32>,
}

fn vector_cache() -> &'static Mutex<Vec<Arc<CachedVectorSpace>>> {
    static CACHE: OnceLock<Mutex<Vec<Arc<CachedVectorSpace>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn lookup_vector_space(key: VectorCacheKey) -> Option<Arc<CachedVectorSpace>> {
    let mut guard = vector_cache().lock().ok()?;
    let pos = guard.iter().position(|entry| entry.key == key)?;
    let entry = guard.remove(pos);
    guard.push(entry.clone());
    Some(entry)
}

fn store_vector_space(space: Arc<CachedVectorSpace>) {
    if let Ok(mut guard) = vector_cache().lock() {
        guard.retain(|entry| entry.key != space.key);
        if guard.len() >= MAX_CACHED_VECTOR_SPACES {
            guard.remove(0);
        }
        guard.push(space);
    }
}

fn load_vector_space(
    db: &Connection,
    key: VectorCacheKey,
    cancel: &Cancellation,
) -> Result<Arc<CachedVectorSpace>, SemanticError> {
    let has_pdf_witnesses = key.retained
        && db.query_row(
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
    let expected_bytes = key.dims * size_of::<f32>();
    let mut statement = db.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut docs: Vec<CachedDoc> = Vec::new();
    let mut chunks: Vec<CachedChunk> = Vec::new();
    let mut vectors: Vec<f32> = Vec::new();
    while let Some(row) = rows.next()? {
        check_active(cancel)?;
        let root = row.get::<_, u32>(0)? as usize;
        let relative = row
            .get_ref(1)?
            .as_blob()
            .map_err(|_| SemanticError::InvalidCache)?;
        let version: [u8; 56] = row.get(2)?;
        let same_doc = docs.last().is_some_and(|doc| {
            doc.key.root == root && doc.key.relative.as_os_str().as_bytes() == relative
        });
        if same_doc {
            if docs.last().is_some_and(|doc| doc.version != version) {
                return Err(SemanticError::InvalidCache);
            }
        } else {
            let rel_path = PathBuf::from(OsString::from_vec(relative.to_vec()));
            let doc_kind = Kind::of_research_path(&rel_path);
            let start_idx = chunks.len();
            docs.push(CachedDoc {
                key: DocumentKey {
                    root,
                    relative: rel_path,
                },
                version,
                kind: doc_kind,
                chunk_range: start_idx..start_idx,
            });
        }
        let bytes = row
            .get_ref(6)?
            .as_blob()
            .map_err(|_| SemanticError::InvalidCache)?;
        if bytes.len() != expected_bytes {
            return Err(SemanticError::InvalidCache);
        }
        let (lanes, _) = bytes.as_chunks::<4>();
        vectors.reserve(key.dims);
        for chunk in lanes {
            let val = f32::from_le_bytes(*chunk);
            if !val.is_finite() {
                return Err(SemanticError::InvalidCache);
            }
            vectors.push(val);
        }
        let page: u32 = row.get(3)?;
        let start = row.get::<_, u32>(4)? as usize;
        let end = row.get::<_, u32>(5)? as usize;
        let pdf_digest: Option<[u8; 32]> = row.get(7)?;
        chunks.push(CachedChunk {
            page,
            start,
            end,
            pdf_digest,
        });
        if let Some(doc) = docs.last_mut() {
            doc.chunk_range.end = chunks.len();
        }
    }
    Ok(Arc::new(CachedVectorSpace {
        key,
        docs,
        chunks,
        vectors,
    }))
}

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
             PRAGMA max_page_count=524288;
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

const MULTI_CHUNK_FLOOR: f64 = 0.35;
const SECOND_CHUNK_WEIGHT: f64 = 0.05;
const THIRD_CHUNK_WEIGHT: f64 = 0.025;

struct DocumentBest {
    candidate: Candidate,
    top_sims: [f64; 3],
}

impl DocumentBest {
    fn new(candidate: Candidate) -> Self {
        let sim = candidate.similarity;
        Self {
            candidate,
            top_sims: [sim, f64::NEG_INFINITY, f64::NEG_INFINITY],
        }
    }

    fn record_similarity(&mut self, similarity: f64) -> bool {
        if similarity > self.top_sims[0] {
            self.top_sims[2] = self.top_sims[1];
            self.top_sims[1] = self.top_sims[0];
            self.top_sims[0] = similarity;
            true
        } else if similarity > self.top_sims[1] {
            self.top_sims[2] = self.top_sims[1];
            self.top_sims[1] = similarity;
            false
        } else if similarity > self.top_sims[2] {
            self.top_sims[2] = similarity;
            false
        } else {
            false
        }
    }

    fn into_candidate(mut self) -> Candidate {
        self.candidate.similarity = aggregate_doc_similarity(self.top_sims);
        self.candidate
    }
}

fn aggregate_doc_similarity(top_sims: [f64; 3]) -> f64 {
    let mut score = top_sims[0];
    if top_sims[1] > MULTI_CHUNK_FLOOR {
        score += SECOND_CHUNK_WEIGHT * top_sims[1];
    }
    if top_sims[2] > MULTI_CHUNK_FLOOR {
        score += THIRD_CHUNK_WEIGHT * top_sims[2];
    }
    score
}

pub(super) fn nearest(
    db: &Connection,
    query: &[f32],
    kind: Option<Kind>,
    retained: bool,
    cancel: &Cancellation,
    mut admit: impl FnMut(&Candidate) -> Result<bool, TextIndexError>,
) -> Result<Vec<Candidate>, SemanticError> {
    let dims = query.len();
    if let Some(pub_meta) = Publication::read(db)?
        && dims > 0
    {
        let cache_key = VectorCacheKey {
            revision: pub_meta.revision,
            topology: pub_meta.topology,
            model: pub_meta.model,
            retained,
            dims,
        };
        let space = if let Some(hit) = lookup_vector_space(cache_key) {
            hit
        } else {
            let loaded = load_vector_space(db, cache_key, cancel)?;
            store_vector_space(loaded.clone());
            loaded
        };
        let mut candidates = Vec::new();
        for doc in &space.docs {
            check_active(cancel)?;
            if kind.is_some_and(|want| doc.kind != Some(want)) {
                continue;
            }
            let mut best: Option<DocumentBest> = None;
            for idx in doc.chunk_range.clone() {
                let offset = idx * dims;
                let similarity = dot_product_f32(&space.vectors[offset..offset + dims], query);
                if !similarity.is_finite() {
                    return Err(SemanticError::InvalidCache);
                }
                let is_new_best = match best.as_mut() {
                    Some(existing) => existing.record_similarity(similarity),
                    None => true,
                };
                if is_new_best {
                    let meta = &space.chunks[idx];
                    let byte_range = meta.start..meta.end;
                    let candidate = Candidate {
                        key: doc.key.clone(),
                        version: doc.version,
                        part: if meta.page == 0 {
                            SemanticPart::Text { byte_range }
                        } else {
                            SemanticPart::Pdf {
                                page: meta.page,
                                byte_range,
                            }
                        },
                        pdf_digest: meta.pdf_digest,
                        similarity,
                    };
                    match best.as_mut() {
                        Some(existing) => existing.candidate = candidate,
                        None => best = Some(DocumentBest::new(candidate)),
                    }
                }
            }
            if let Some(doc_best) = best {
                keep_best(&mut candidates, doc_best.into_candidate(), &mut admit)?;
            }
        }
        return Ok(candidates);
    }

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
    let mut best: Option<DocumentBest> = None;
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
                keep_best(&mut candidates, previous.into_candidate(), &mut admit)?;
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
        let similarity = dot_product(bytes, query);
        if !similarity.is_finite() {
            return Err(SemanticError::InvalidCache);
        }
        let is_new_best = match best.as_mut() {
            Some(existing) => existing.record_similarity(similarity),
            None => true,
        };
        if is_new_best {
            if row.get::<_, [u8; 56]>(2)? != *version {
                return Err(SemanticError::InvalidCache);
            }
            let page: u32 = row.get(3)?;
            let byte_range = row.get::<_, u32>(4)? as usize..row.get::<_, u32>(5)? as usize;
            let candidate = Candidate {
                key: key.clone(),
                version: *version,
                part: if page == 0 {
                    SemanticPart::Text { byte_range }
                } else {
                    SemanticPart::Pdf { page, byte_range }
                },
                pdf_digest: row.get(7)?,
                similarity,
            };
            match best.as_mut() {
                Some(existing) => existing.candidate = candidate,
                None => best = Some(DocumentBest::new(candidate)),
            }
        }
    }
    if let Some(last) = best {
        keep_best(&mut candidates, last.into_candidate(), &mut admit)?;
    }
    Ok(candidates)
}

#[inline]
fn dot_product_f32(values: &[f32], query: &[f32]) -> f64 {
    let mut acc = [0.0f64; 8];
    let (pairs_v, tail_v) = values.as_chunks::<8>();
    let (pairs_q, tail_q) = query.as_chunks::<8>();
    for (v, q) in pairs_v.iter().zip(pairs_q) {
        for lane in 0..8 {
            acc[lane] += f64::from(v[lane]) * f64::from(q[lane]);
        }
    }
    let mut total =
        ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    for (&value, &query) in tail_v.iter().zip(tail_q) {
        total += f64::from(value) * f64::from(query);
    }
    total
}

#[inline]
fn dot_product(bytes: &[u8], query: &[f32]) -> f64 {
    let (values, _) = bytes.as_chunks::<4>();
    let mut acc = [0.0f64; 8];
    let (pairs_v, tail_v) = values.as_chunks::<8>();
    let (pairs_q, tail_q) = query.as_chunks::<8>();
    for (v, q) in pairs_v.iter().zip(pairs_q) {
        for lane in 0..8 {
            acc[lane] += f64::from(f32::from_le_bytes(v[lane])) * f64::from(q[lane]);
        }
    }
    let mut total =
        ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    for (value, query) in tail_v.iter().zip(tail_q) {
        total += f64::from(f32::from_le_bytes(*value)) * f64::from(*query);
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrolled_dot_product_matches_scalar_reference() {
        for dims in [2usize, 7, 8, 13, 256] {
            let lhs: Vec<f32> = (0..dims).map(|i| ((i as f32) * 0.137).sin()).collect();
            let rhs: Vec<f32> = (0..dims).map(|i| ((i as f32) * 0.293).cos()).collect();
            let bytes: Vec<u8> = lhs.iter().flat_map(|v| v.to_le_bytes()).collect();
            let expected: f64 = lhs
                .iter()
                .zip(&rhs)
                .map(|(a, b)| f64::from(*a) * f64::from(*b))
                .sum();
            let actual = dot_product(&bytes, &rhs);
            assert!(
                (actual - expected).abs() < 1e-12,
                "dims={dims}: actual={actual} expected={expected}"
            );
        }
    }

    #[test]
    fn multi_chunk_aggregation_boosts_multi_section_matches_above_noise_floor() {
        let single = aggregate_doc_similarity([0.75, 0.20, 0.10]);
        let multi = aggregate_doc_similarity([0.75, 0.70, 0.60]);
        assert!((single - 0.75).abs() < 1e-12);
        assert!(multi > single);
        assert!((multi - (0.75 + 0.05 * 0.70 + 0.025 * 0.60)).abs() < 1e-12);
    }
}
