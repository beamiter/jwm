//! Local review records bound to an explicitly saved SFTP source.

use super::{
    AssetLabel, Result, Root, SourceMark, SourceMarkPatch, SpaceId, Store, StoreError,
    remote_sources, source_marks,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const SCHEMA_V15: &str = "
CREATE TABLE IF NOT EXISTS remote_marks (
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    root TEXT NOT NULL,
    uri TEXT NOT NULL,
    starred INTEGER NOT NULL DEFAULT 0 CHECK (starred IN (0,1)),
    label TEXT NOT NULL DEFAULT '' CHECK (label IN ('','important','todo','done')),
    note TEXT NOT NULL DEFAULT '' CHECK (length(note)<=4000),
    updated_at INTEGER NOT NULL CHECK(updated_at>=0),
    PRIMARY KEY(space_id,root,uri)
) STRICT, WITHOUT ROWID;
";

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct RemoteMarkTarget {
    pub root: String,
    pub uri: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteMark {
    pub root: String,
    pub uri: String,
    pub starred: bool,
    pub label: AssetLabel,
    pub note: String,
}

impl RemoteMark {
    pub fn empty(target: &RemoteMarkTarget) -> Self {
        Self {
            root: target.root.clone(),
            uri: target.uri.clone(),
            starred: false,
            label: AssetLabel::None,
            note: String::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssetMarkTarget {
    Local { root: Root, path: PathBuf },
    Sftp(RemoteMarkTarget),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AssetMark {
    Local(SourceMark),
    Sftp(RemoteMark),
}

/// Require canonical addresses with the same authority and a component boundary.
pub fn remote_mark_within(root: &str, uri: &str) -> bool {
    if remote_sources::validate(root).is_err() || remote_sources::validate(uri).is_err() {
        return false;
    }
    let Some(root_tail) = root.strip_prefix("sftp://") else {
        return false;
    };
    let Some(uri_tail) = uri.strip_prefix("sftp://") else {
        return false;
    };
    let Some((root_host, root_path)) = root_tail.split_once('/') else {
        return false;
    };
    let Some((host, path)) = uri_tail.split_once('/') else {
        return false;
    };
    root_host == host
        && (root_path.is_empty()
            || path == root_path
            || path
                .strip_prefix(root_path)
                .is_some_and(|tail| tail.starts_with('/')))
}

fn validate_target(target: &RemoteMarkTarget) -> Result<()> {
    if remote_mark_within(&target.root, &target.uri) {
        Ok(())
    } else {
        Err(StoreError::RootNotAuthorized)
    }
}

fn granted(db: &Connection, space: SpaceId, root: &str) -> Result<()> {
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM remote_sources WHERE space_id=? AND uri=?)",
        params![space.0, root],
        |row| row.get::<_, bool>(0),
    )? {
        Ok(())
    } else {
        Err(StoreError::RootNotAuthorized)
    }
}

fn read_mark(row: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteMark> {
    Ok(RemoteMark {
        root: row.get(0)?,
        uri: row.get(1)?,
        starred: row.get(2)?,
        label: AssetLabel::from_sql(row.get(3)?)?,
        note: row.get(4)?,
    })
}

impl Store {
    pub fn remote_marks(&self, space: SpaceId) -> Result<Vec<RemoteMark>> {
        let mut query=self.0.prepare("SELECT m.root,m.uri,m.starred,m.label,m.note FROM remote_marks m JOIN remote_sources r ON r.space_id=m.space_id AND r.uri=m.root WHERE m.space_id=? ORDER BY m.root,m.uri")?;
        Ok(query
            .query_map([space.0], read_mark)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn remote_mark(
        &self,
        space: SpaceId,
        target: &RemoteMarkTarget,
    ) -> Result<Option<RemoteMark>> {
        validate_target(target)?;
        granted(&self.0, space, &target.root)?;
        Ok(self.0.query_row("SELECT root,uri,starred,label,note FROM remote_marks WHERE space_id=? AND root=? AND uri=?",params![space.0,target.root,target.uri],read_mark).optional()?)
    }

    pub fn set_remote_mark(
        &mut self,
        space: SpaceId,
        target: &RemoteMarkTarget,
        patch: SourceMarkPatch,
    ) -> Result<RemoteMark> {
        Ok(self
            .set_remote_marks(space, std::slice::from_ref(target), patch)?
            .remove(0))
    }

    pub fn set_remote_marks(
        &mut self,
        space: SpaceId,
        targets: &[RemoteMarkTarget],
        patch: SourceMarkPatch,
    ) -> Result<Vec<RemoteMark>> {
        source_marks::validate_patch(targets.len(), &patch)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = set_in(&tx, space, targets, &patch)?;
        tx.commit()?;
        Ok(result)
    }

    /// Apply one patch to an explicit local/SFTP selection in a single transaction.
    pub fn set_asset_marks(
        &mut self,
        space: SpaceId,
        targets: &[AssetMarkTarget],
        patch: SourceMarkPatch,
    ) -> Result<Vec<AssetMark>> {
        source_marks::validate_patch(targets.len(), &patch)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut result = Vec::with_capacity(targets.len());
        for target in targets {
            match target {
                AssetMarkTarget::Local { root, path } => {
                    result.extend(
                        source_marks::set_in(&tx, space, &[(root.clone(), path.clone())], &patch)?
                            .into_iter()
                            .map(AssetMark::Local),
                    );
                }
                AssetMarkTarget::Sftp(target) => {
                    result.extend(
                        set_in(&tx, space, std::slice::from_ref(target), &patch)?
                            .into_iter()
                            .map(AssetMark::Sftp),
                    );
                }
            }
        }
        tx.commit()?;
        Ok(result)
    }
}

fn set_in(
    db: &Connection,
    space: SpaceId,
    targets: &[RemoteMarkTarget],
    patch: &SourceMarkPatch,
) -> Result<Vec<RemoteMark>> {
    let mut seen = BTreeSet::new();
    let mut result = Vec::with_capacity(targets.len());
    for target in targets {
        validate_target(target)?;
        granted(db, space, &target.root)?;
        if !seen.insert(target) {
            continue;
        }
        let mut value=db.query_row("SELECT root,uri,starred,label,note FROM remote_marks WHERE space_id=? AND root=? AND uri=?",params![space.0,target.root,target.uri],read_mark).optional()?.unwrap_or_else(||RemoteMark::empty(target));
        if let Some(starred) = patch.starred {
            value.starred = starred;
        }
        if let Some(label) = patch.label {
            value.label = label;
        }
        if let Some(note) = &patch.note {
            value.note = note.clone();
        }
        if !value.starred && value.label == AssetLabel::None && value.note.is_empty() {
            db.execute(
                "DELETE FROM remote_marks WHERE space_id=? AND root=? AND uri=?",
                params![space.0, target.root, target.uri],
            )?;
        } else {
            let updated = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .min(i64::MAX as u64) as i64;
            db.execute("INSERT INTO remote_marks(space_id,root,uri,starred,label,note,updated_at) VALUES(?,?,?,?,?,?,?) ON CONFLICT(space_id,root,uri) DO UPDATE SET starred=excluded.starred,label=excluded.label,note=excluded.note,updated_at=excluded.updated_at",params![space.0,target.root,target.uri,value.starred,value.label.id(),value.note,updated])?;
        }
        result.push(value);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_marks_and_mixed_batches_keep_exact_grants_and_rollback_together() {
        let folder = std::env::temp_dir().join(format!(
            "jwm-remote-marks-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&folder).unwrap();
        let space = store.create_space("Mixed assets").unwrap();
        let other = store.create_space("Other").unwrap();
        let local = Root {
            path: "/experiments".into(),
            identity: b"test-root".to_vec(),
        };
        store
            .allow_root(space, &local.path, &local.identity)
            .unwrap();
        let root = "sftp://alice@host.example/results";
        store.add_remote_source(space, root).unwrap();
        let target = RemoteMarkTarget {
            root: root.into(),
            uri: format!("{root}/run/report.md"),
        };
        store
            .set_remote_mark(
                space,
                &target,
                SourceMarkPatch {
                    note: Some("review baseline".into()),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        let targets = [
            AssetMarkTarget::Local {
                root: local.clone(),
                path: local.path.join("local.md"),
            },
            AssetMarkTarget::Sftp(target.clone()),
        ];
        let values = store
            .set_asset_marks(
                space,
                &targets,
                SourceMarkPatch {
                    starred: Some(true),
                    label: Some(AssetLabel::Important),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        assert_eq!(values.len(), 2);
        assert!(
            store
                .source_mark(space, &local.path.join("local.md"))
                .unwrap()
                .unwrap()
                .starred
        );
        let value = store.remote_mark(space, &target).unwrap().unwrap();
        assert!(value.starred);
        assert_eq!(value.note, "review baseline");
        let bad = RemoteMarkTarget {
            root: root.into(),
            uri: "sftp://alice@host.example/results-other/escape.md".into(),
        };
        assert!(
            store
                .set_asset_marks(
                    space,
                    &[targets[0].clone(), AssetMarkTarget::Sftp(bad)],
                    SourceMarkPatch {
                        starred: Some(false),
                        ..SourceMarkPatch::default()
                    }
                )
                .is_err()
        );
        assert!(
            store
                .source_mark(space, &local.path.join("local.md"))
                .unwrap()
                .unwrap()
                .starred
        );
        assert!(
            store
                .set_remote_marks(
                    other,
                    std::slice::from_ref(&target),
                    SourceMarkPatch::default()
                )
                .is_err()
        );
        assert!(
            store
                .set_remote_mark(
                    space,
                    &RemoteMarkTarget {
                        root: root.into(),
                        uri: format!("{root}/../private.md")
                    },
                    SourceMarkPatch::default()
                )
                .is_err()
        );
        assert!(
            store
                .set_remote_mark(
                    space,
                    &target,
                    SourceMarkPatch {
                        note: Some("x".repeat(4001)),
                        ..SourceMarkPatch::default()
                    }
                )
                .is_err()
        );
        store.remove_remote_source(space, root).unwrap();
        assert!(store.remote_marks(space).unwrap().is_empty());
        assert!(store.remote_mark(space, &target).is_err());
        store.add_remote_source(space, root).unwrap();
        drop(store);
        let store = Store::at(&folder).unwrap();
        assert_eq!(store.remote_mark(space, &target).unwrap().unwrap(), value);
        let backup = folder.join("backup");
        store
            .export_bundle(&backup, false, &jwm_file_core::Cancellation::default())
            .unwrap();
        assert!(
            std::fs::read_to_string(backup.join("records.jsonl"))
                .unwrap()
                .contains("remote_mark")
        );
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn migration_from_v14_adds_marks_without_collecting_documents() {
        let folder = std::env::temp_dir().join(format!(
            "jwm-remote-mark-migration-{}",
            crate::markdown::new_id().unwrap()
        ));
        let store = Store::at(&folder).unwrap();
        let space = store.create_space("Older profile").unwrap();
        store
            .0
            .execute_batch("DROP TABLE remote_marks; PRAGMA user_version=14;")
            .unwrap();
        drop(store);
        let mut store = Store::at(&folder).unwrap();
        assert_eq!(
            store
                .0
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            super::super::SCHEMA_VERSION
        );
        let root = "sftp://alice@host.example/reports";
        store.add_remote_source(space, root).unwrap();
        let target = RemoteMarkTarget {
            root: root.into(),
            uri: root.into(),
        };
        store
            .set_remote_mark(
                space,
                &target,
                SourceMarkPatch {
                    starred: Some(true),
                    ..SourceMarkPatch::default()
                },
            )
            .unwrap();
        assert!(store.remote_mark(space, &target).unwrap().unwrap().starred);
        assert!(store.documents(space, None).unwrap().is_empty());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn canonical_remote_scope_rejects_credentials_and_component_escapes() {
        assert!(remote_mark_within(
            "sftp://user@host/root",
            "sftp://user@host/root"
        ));
        assert!(remote_mark_within(
            "sftp://user@host/",
            "sftp://user@host/child.md"
        ));
        assert!(remote_mark_within(
            "sftp://user@host/root",
            "sftp://user@host/root/%E6%96%87.md"
        ));
        for uri in [
            "sftp://user:secret@host/root/a",
            "sftp://user@other/root/a",
            "sftp://user@host/root-old/a",
            "sftp://user@host/root/%2e%2e/a",
            "sftp://user@host/root//a",
            "sftp://user@host/root/a?token=x",
        ] {
            assert!(!remote_mark_within("sftp://user@host/root", uri), "{uri}");
        }
    }
}
