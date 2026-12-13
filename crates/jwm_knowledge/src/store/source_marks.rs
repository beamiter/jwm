//! Source-level favorites and review notes, independent from reading membership.

use super::{Result, Root, SpaceId, Store, StoreError, absolute_path, decode_path};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const SCHEMA_V13: &str = "
CREATE TABLE IF NOT EXISTS source_marks (
    space_id INTEGER NOT NULL,
    root_id INTEGER NOT NULL,
    path BLOB NOT NULL,
    starred INTEGER NOT NULL DEFAULT 0 CHECK (starred IN (0, 1)),
    label TEXT NOT NULL DEFAULT '' CHECK (label IN ('', 'important', 'todo', 'done')),
    note TEXT NOT NULL DEFAULT '' CHECK (length(note) <= 4000),
    updated_at INTEGER NOT NULL CHECK (updated_at >= 0),
    PRIMARY KEY (space_id, path),
    FOREIGN KEY (space_id) REFERENCES spaces(id) ON DELETE CASCADE,
    FOREIGN KEY (root_id) REFERENCES roots(id)
) STRICT, WITHOUT ROWID;
";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AssetLabel {
    #[default]
    None,
    Important,
    Todo,
    Done,
}

impl AssetLabel {
    pub const ALL: [Self; 4] = [Self::None, Self::Important, Self::Todo, Self::Done];

    pub fn id(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Important => "important",
            Self::Todo => "todo",
            Self::Done => "done",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "未标记",
            Self::Important => "重点跟进",
            Self::Todo => "待复盘",
            Self::Done => "已归档",
        }
    }

    pub(super) fn from_sql(value: String) -> rusqlite::Result<Self> {
        Self::ALL
            .into_iter()
            .find(|label| label.id() == value)
            .ok_or(rusqlite::Error::InvalidQuery)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SourceMark {
    pub path: PathBuf,
    pub starred: bool,
    pub label: AssetLabel,
    pub note: String,
}

#[derive(Clone, Debug, Default)]
pub struct SourceMarkPatch {
    pub starred: Option<bool>,
    pub label: Option<AssetLabel>,
    pub note: Option<String>,
}

fn read_mark(row: &rusqlite::Row<'_>) -> rusqlite::Result<SourceMark> {
    Ok(SourceMark {
        path: decode_path(row.get(0)?),
        starred: row.get(1)?,
        label: AssetLabel::from_sql(row.get(2)?)?,
        note: row.get(3)?,
    })
}

impl Store {
    /// Read durable marks in the space's currently authorized roots, including folders.
    pub fn source_marks(&self, space: SpaceId) -> Result<Vec<SourceMark>> {
        let mut query = self.0.prepare(
            "SELECT m.path, m.starred, m.label, m.note FROM source_marks m
             JOIN space_roots sr ON sr.space_id=m.space_id AND sr.root_id=m.root_id
             WHERE m.space_id=? ORDER BY m.path",
        )?;
        Ok(query
            .query_map([space.0], read_mark)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn source_mark(&self, space: SpaceId, path: &Path) -> Result<Option<SourceMark>> {
        let path = absolute_path(path)?;
        Ok(self
            .0
            .query_row(
                "SELECT m.path, m.starred, m.label, m.note FROM source_marks m
                 JOIN space_roots sr ON sr.space_id=m.space_id AND sr.root_id=m.root_id
                 WHERE m.space_id=? AND m.path=?",
                params![space.0, path],
                read_mark,
            )
            .optional()?)
    }

    /// Apply only changed fields in one transaction after rechecking root authorization.
    /// The caller supplies a verified root observation and a path inside it.
    pub fn set_source_mark(
        &mut self,
        space: SpaceId,
        root: &Root,
        path: &Path,
        patch: SourceMarkPatch,
    ) -> Result<SourceMark> {
        let mut marks =
            self.set_source_marks(space, &[(root.clone(), path.to_path_buf())], patch)?;
        Ok(marks.remove(0))
    }

    /// Apply the same patch atomically to a bounded, explicit selection.
    pub fn set_source_marks(
        &mut self,
        space: SpaceId,
        targets: &[(Root, PathBuf)],
        patch: SourceMarkPatch,
    ) -> Result<Vec<SourceMark>> {
        validate_patch(targets.len(), &patch)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let marks = set_in(&tx, space, targets, &patch)?;
        tx.commit()?;
        Ok(marks)
    }
}

pub(super) fn validate_patch(count: usize, patch: &SourceMarkPatch) -> Result<()> {
    if count == 0 || count > 2000 {
        return Err(StoreError::Invalid(
            "Select between one and 2000 source files",
        ));
    }
    if patch
        .note
        .as_ref()
        .is_some_and(|note| note.chars().count() > 4000 || note.contains('\0'))
    {
        return Err(StoreError::Invalid(
            "Source note must contain at most 4000 characters",
        ));
    }
    Ok(())
}

pub(super) fn set_in(
    tx: &rusqlite::Connection,
    space: SpaceId,
    targets: &[(Root, PathBuf)],
    patch: &SourceMarkPatch,
) -> Result<Vec<SourceMark>> {
    let mut marks = Vec::with_capacity(targets.len());
    let mut seen = std::collections::BTreeSet::new();
    for (root, path) in targets {
        if !path.starts_with(&root.path) {
            return Err(StoreError::RootNotAuthorized);
        }
        let raw_path = absolute_path(path)?;
        let raw_root = absolute_path(&root.path)?;
        let root_id: i64 = tx
            .query_row(
                "SELECT r.id FROM roots r JOIN space_roots sr ON sr.root_id=r.id
         WHERE sr.space_id=? AND r.path=? AND r.identity=?",
                params![space.0, raw_root, root.identity],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::RootNotAuthorized)?;
        if !seen.insert(raw_path) {
            continue;
        }
        let mut mark = tx
        .query_row(
            "SELECT path, starred, label, note FROM source_marks WHERE space_id=? AND path=? AND root_id=?",
            params![space.0, raw_path, root_id],
            read_mark,
        )
        .optional()?
        .unwrap_or_else(|| SourceMark {
            path: path.to_path_buf(),
            ..SourceMark::default()
        });
        if let Some(starred) = patch.starred {
            mark.starred = starred;
        }
        if let Some(label) = patch.label {
            mark.label = label;
        }
        if let Some(note) = patch.note.clone() {
            mark.note = note;
        }
        if !mark.starred && mark.label == AssetLabel::None && mark.note.is_empty() {
            tx.execute(
                "DELETE FROM source_marks WHERE space_id=? AND path=?",
                params![space.0, raw_path],
            )?;
        } else {
            let updated_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .min(i64::MAX as u64) as i64;
            tx.execute(
            "INSERT INTO source_marks(space_id,root_id,path,starred,label,note,updated_at) VALUES (?,?,?,?,?,?,?)
             ON CONFLICT(space_id,path) DO UPDATE SET root_id=excluded.root_id,starred=excluded.starred,
                 label=excluded.label,note=excluded.note,updated_at=excluded.updated_at",
            params![space.0, root_id, raw_path, mark.starred, mark.label.id(), mark.note, updated_at],
        )?;
        }
        marks.push(mark);
    }
    Ok(marks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn batch_marks_are_atomic_scoped_and_preserve_unselected_records() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-source-mark-batch-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let space = store.create_space("Batch").unwrap();
        let root = Root {
            path: PathBuf::from("/research"),
            identity: b"batch root".to_vec(),
        };
        store.allow_root(space, &root.path, &root.identity).unwrap();
        let first = root.path.join("first.md");
        let second = root.path.join("second.md");
        let unselected = root.path.join("untouched.md");
        store
            .set_source_mark(
                space,
                &root,
                &first,
                SourceMarkPatch {
                    note: Some("existing note".into()),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        store
            .set_source_mark(
                space,
                &root,
                &unselected,
                SourceMarkPatch {
                    label: Some(AssetLabel::Todo),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        let invalid = Root {
            identity: b"replaced".to_vec(),
            ..root.clone()
        };
        assert!(
            store
                .set_source_marks(
                    space,
                    &[(root.clone(), first.clone()), (invalid, second.clone())],
                    SourceMarkPatch {
                        starred: Some(true),
                        ..SourceMarkPatch::default()
                    }
                )
                .is_err()
        );
        assert!(!store.source_mark(space, &first).unwrap().unwrap().starred);
        assert!(store.source_mark(space, &second).unwrap().is_none());
        let values = store
            .set_source_marks(
                space,
                &[
                    (root.clone(), first.clone()),
                    (root.clone(), second.clone()),
                    (root.clone(), first.clone()),
                ],
                SourceMarkPatch {
                    starred: Some(true),
                    label: Some(AssetLabel::Important),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        assert_eq!(values.len(), 2);
        assert!(
            values
                .iter()
                .all(|mark| mark.starred && mark.label == AssetLabel::Important)
        );
        assert_eq!(
            store.source_mark(space, &first).unwrap().unwrap().note,
            "existing note"
        );
        let untouched = store.source_mark(space, &unselected).unwrap().unwrap();
        assert!(!untouched.starred);
        assert_eq!(untouched.label, AssetLabel::Todo);
        drop(store);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn marks_survive_reopen_preserve_independent_fields_and_follow_root_authorization() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-source-marks-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let space = store.create_space("Research").unwrap();
        let root = Root {
            path: PathBuf::from("/research"),
            identity: b"root identity".to_vec(),
        };
        store.allow_root(space, &root.path, &root.identity).unwrap();
        let path = root.path.join("project/report.html");
        store
            .set_source_mark(
                space,
                &root,
                &path,
                SourceMarkPatch {
                    starred: Some(true),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        store
            .set_source_mark(
                space,
                &root,
                &path,
                SourceMarkPatch {
                    label: Some(AssetLabel::Important),
                    note: Some("Check the next evaluation".into()),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        store
            .set_source_mark(
                space,
                &root,
                &root.path,
                SourceMarkPatch {
                    label: Some(AssetLabel::Todo),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        assert!(store.documents(space, None).unwrap().is_empty());
        drop(store);
        let mut store = Store::at(&directory).unwrap();
        let mark = store.source_mark(space, &path).unwrap().unwrap();
        assert!(mark.starred);
        assert_eq!(mark.label, AssetLabel::Important);
        assert_eq!(mark.note, "Check the next evaluation");
        assert_eq!(store.source_marks(space).unwrap().len(), 2);
        assert!(matches!(
            store.set_source_mark(
                space,
                &root,
                Path::new("/research-other/x"),
                SourceMarkPatch::default()
            ),
            Err(StoreError::RootNotAuthorized)
        ));
        let backup = directory.join("export");
        store
            .export_bundle(&backup, false, &jwm_file_core::Cancellation::default())
            .unwrap();
        let manifest = fs::read_to_string(backup.join("records.jsonl")).unwrap();
        assert!(manifest.lines().any(|entry| {
            let entry: serde_json::Value = serde_json::from_str(entry).unwrap();
            entry["record"] == "source_mark"
                && entry["starred"] == 1
                && entry["note"] == "Check the next evaluation"
        }));
        store.revoke_root(space, &root.path).unwrap();
        assert!(store.source_marks(space).unwrap().is_empty());
        assert!(matches!(
            store.set_source_mark(space, &root, &path, SourceMarkPatch::default()),
            Err(StoreError::RootNotAuthorized)
        ));
        store.allow_root(space, &root.path, &root.identity).unwrap();
        assert!(store.source_mark(space, &path).unwrap().unwrap().starred);
        // A v12 profile creates the mark table without disturbing existing spaces.
        store
            .0
            .execute_batch("DROP TABLE source_marks; PRAGMA user_version=12;")
            .unwrap();
        drop(store);
        let store = Store::at(&directory).unwrap();
        assert_eq!(store.spaces().unwrap()[0].0, space);
        assert!(store.source_marks(space).unwrap().is_empty());
        drop(store);
        fs::remove_dir_all(directory).unwrap();
    }
}
