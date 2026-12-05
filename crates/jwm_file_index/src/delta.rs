use super::*;
use rusqlite::{Statement, Transaction};
use std::collections::{BTreeMap, BTreeSet};

/// All eligible immediate children observed via one pinned directory handle.
/// Paths are native keys relative to the selected root.
pub struct DirectoryDelta {
    pub parent: PathBuf,
    pub identity: FileIdentity,
    pub namespace_changed: bool,
    pub entries: Vec<(PathBuf, IndexedItem)>,
}

pub(super) const INSERT_ENTRY: &str =
    "INSERT INTO entries(root_id,raw_key,parent_key,depth,folded,item_identity,parent_identity,regular,directory)
     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)";

pub(super) fn insert_entry(
    stmt: &mut Statement<'_>,
    characters: &mut query::CharacterSet,
    id: i64,
    path: &Path,
    item: IndexedItem,
) -> Result<(), IndexError> {
    let name = path.file_name().ok_or(IndexError::Incomplete)?;
    let parent = path.parent().ok_or(IndexError::Incomplete)?;
    let folded = jwm_file_core::display_native_name(name).to_lowercase();
    stmt.execute(params![
        id,
        path.as_os_str().as_bytes(),
        parent.as_os_str().as_bytes(),
        parent.components().count() as i64,
        folded,
        encode_identity(item.identity).as_slice(),
        encode_identity(item.parent_identity).as_slice(),
        item.regular,
        item.directory,
    ])?;
    characters.observe(&folded);
    Ok(())
}

// Private A/B candidate: only the opt-in full-build test uses this staging
// buffer. Preserve the same bindings and predicates as INSERT_ENTRY.
pub(super) const REBUILD_ROW_BATCH: usize = 32;

struct PackedIdentity([u8; 16]);

impl rusqlite::ToSql for PackedIdentity {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(rusqlite::types::ToSqlOutput::Borrowed(
            rusqlite::types::ValueRef::Blob(&self.0),
        ))
    }
}

pub(super) struct RebuildRow {
    raw: Vec<u8>,
    parent: Vec<u8>,
    depth: i64,
    folded: String,
    item_identity: PackedIdentity,
    parent_identity: PackedIdentity,
    regular: bool,
    directory: bool,
}

impl RebuildRow {
    pub(super) fn new(
        characters: &mut query::CharacterSet,
        path: &Path,
        item: IndexedItem,
    ) -> Result<Self, IndexError> {
        let name = path.file_name().ok_or(IndexError::Incomplete)?;
        let parent = path.parent().ok_or(IndexError::Incomplete)?;
        let folded = jwm_file_core::display_native_name(name).to_lowercase();
        characters.observe(&folded);
        Ok(Self {
            raw: path.as_os_str().as_bytes().to_vec(),
            parent: parent.as_os_str().as_bytes().to_vec(),
            depth: parent.components().count() as i64,
            folded,
            item_identity: PackedIdentity(encode_identity(item.identity)),
            parent_identity: PackedIdentity(encode_identity(item.parent_identity)),
            regular: item.regular,
            directory: item.directory,
        })
    }
}

pub(super) fn prepare_rebuild_batch<'a>(
    tx: &'a Transaction<'_>,
    row_count: usize,
) -> Result<Statement<'a>, IndexError> {
    assert!((1..=REBUILD_ROW_BATCH).contains(&row_count));
    let sql = format!(
        "INSERT INTO entries(root_id,raw_key,parent_key,depth,folded,item_identity,parent_identity,regular,directory) VALUES {}",
        std::iter::repeat_n("(?1,?,?,?,?,?,?,?,?)", row_count)
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok(tx.prepare(&sql)?)
}

pub(super) fn insert_rebuild_batch(
    stmt: &mut Statement<'_>,
    root: i64,
    rows: &[RebuildRow],
    cancel: &Cancellation,
) -> Result<(), IndexError> {
    cancel.check().map_err(IndexError::Walk)?;
    use rusqlite::ToSql;
    let mut bindings: Vec<&dyn ToSql> = Vec::with_capacity(1 + rows.len() * 8);
    bindings.push(&root);
    for row in rows {
        bindings.extend_from_slice(&[
            &row.raw,
            &row.parent,
            &row.depth,
            &row.folded,
            &row.item_identity,
            &row.parent_identity,
            &row.regular,
            &row.directory,
        ]);
    }
    stmt.execute(rusqlite::params_from_iter(bindings))?;
    Ok(())
}

pub(super) fn advance_generation(
    tx: &Transaction<'_>,
    id: i64,
    scope: IndexScope,
) -> Result<IndexScope, IndexError> {
    let next = scope
        .generation
        .checked_add(1)
        .ok_or(IndexError::StaleScope)?;
    let n = tx.execute(
        "UPDATE roots SET generation=?4 WHERE id=?1 AND enabled AND incarnation=?2 AND generation=?3",
        params![id, scope.incarnation.as_slice(), scope.generation, next],
    )?;
    if n != 1 {
        return Err(IndexError::StaleScope);
    }
    Ok(IndexScope {
        generation: next,
        ..scope
    })
}

fn children(
    tx: &Transaction<'_>,
    id: i64,
    parent: &[u8],
    cancel: &Cancellation,
) -> Result<BTreeMap<PathBuf, IndexedItem>, IndexError> {
    let mut stmt = tx.prepare(
        "SELECT raw_key,item_identity,parent_identity,regular,directory FROM entries
         WHERE root_id=?1 AND parent_key=?2",
    )?;
    let mut rows = stmt.query(params![id, parent])?;
    let mut items = BTreeMap::new();
    while let Some(row) = rows.next()? {
        cancel.check().map_err(IndexError::Walk)?;
        let raw: Vec<u8> = row.get(0)?;
        let item = read_item(row)?;
        items.insert(PathBuf::from(OsString::from_vec(raw)), item);
    }
    Ok(items)
}

impl NameIndex {
    /// Publish an entire group of dirty directories, or retain the old generation.
    /// A changed directory tree requires a new watched walk before publication.
    pub fn update_directories(
        &mut self,
        id: i64,
        scope: IndexScope,
        deltas: &[DirectoryDelta],
        options: WalkOptions,
        cancel: &Cancellation,
    ) -> Result<IndexScope, IndexError> {
        let (_, root_identity) = self.completed_root(id, scope)?;
        let mut staged = 0usize;
        for delta in deltas {
            for (path, _) in &delta.entries {
                staged = staged.saturating_add(path.as_os_str().len());
                if staged > MAX_INDEXED_PATH_BYTES {
                    return Err(IndexError::ByteBudget);
                }
                cancel.check().map_err(IndexError::Walk)?;
            }
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut count, mut bytes): (i64, i64) = tx.query_row(
            "SELECT entry_count,path_bytes FROM roots WHERE id=?1 AND max_entries=?2 AND max_dirs=?3
             AND max_depth=?4 AND show_hidden=?5",
            params![id,options.entries as i64,options.directories as i64,options.depth as i64,options.show_hidden],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?.ok_or(IndexError::Incomplete)?;
        let mut changed = false;
        let mut parents = BTreeSet::new();
        let mut insert = tx.prepare(INSERT_ENTRY)?;
        let mut remove = tx.prepare("DELETE FROM entries WHERE root_id=?1 AND raw_key=?2")?;
        for delta in deltas {
            cancel.check().map_err(IndexError::Walk)?;
            changed |= delta.namespace_changed;
            let parent = delta.parent.as_os_str().as_bytes();
            if !parents.insert(parent) {
                return Err(IndexError::Incomplete);
            }
            if parent.is_empty() {
                if delta.identity != root_identity {
                    return Err(IndexError::StaleScope);
                }
            } else {
                let item: Option<Vec<u8>> = tx.query_row(
                    "SELECT item_identity FROM entries WHERE root_id=?1 AND raw_key=?2 AND directory=1",
                    params![id, parent], |r| r.get(0),
                ).optional()?;
                if item.as_deref().and_then(decode_identity) != Some(delta.identity) {
                    return Err(IndexError::Incomplete);
                }
            }
            let mut before = children(&tx, id, parent, cancel)?;
            let mut seen = BTreeSet::new();
            for (path, item) in &delta.entries {
                cancel.check().map_err(IndexError::Walk)?;
                let name = path.file_name().ok_or(IndexError::Incomplete)?;
                let raw = path.as_os_str().as_bytes();
                if delta.parent.join(name).as_os_str().as_bytes() != raw
                    || raw.len() > 4096
                    || raw.contains(&0)
                    || item.parent_identity != delta.identity
                    || item.identity.device != root_identity.device
                    || (item.regular && item.directory)
                    || (!options.show_hidden && name.as_bytes().starts_with(b"."))
                    || !seen.insert(raw)
                {
                    return Err(IndexError::Incomplete);
                }
                let old = before.remove(path);
                if old == Some(*item) {
                    continue;
                }
                if item.directory || old.is_some_and(|i| i.directory) {
                    return Err(IndexError::Incomplete);
                }
                if old.is_some() {
                    remove.execute(params![id, raw])?;
                } else {
                    count += 1;
                    bytes += raw.len() as i64;
                }
                insert_entry(&mut insert, &mut self.characters, id, path, *item)?;
                changed = true;
            }
            for (path, item) in before {
                cancel.check().map_err(IndexError::Walk)?;
                if item.directory {
                    return Err(IndexError::Incomplete);
                }
                let raw = path.as_os_str().as_bytes();
                remove.execute(params![id, raw])?;
                count -= 1;
                bytes -= raw.len() as i64;
                changed = true;
            }
        }
        drop(insert);
        drop(remove);
        if bytes > MAX_INDEXED_PATH_BYTES as i64 {
            return Err(IndexError::ByteBudget);
        }
        if count > options.entries as i64 {
            return Err(IndexError::Incomplete);
        }
        cancel.check().map_err(IndexError::Walk)?;
        let next = if changed {
            tx.execute(
                "UPDATE roots SET entry_count=?1,path_bytes=?2 WHERE id=?3",
                params![count, bytes, id],
            )?;
            advance_generation(&tx, id, scope)?
        } else {
            scope
        };
        tx.commit()?;
        Ok(next)
    }
}
