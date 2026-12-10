//! Recently opened Knowledge references scoped to their source grants.

use super::{Result, Root, SpaceId, Store, StoreError, absolute_path, decode_path};
use jwm_file_core::FileIdentity;
use rusqlite::{TransactionBehavior, params};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const RECENT_LIMIT: i64 = 8;

pub(super) const SCHEMA_V14: &str = "
CREATE TABLE IF NOT EXISTS recent_sources (
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('local','sftp')),
    root BLOB NOT NULL,
    root_identity BLOB NOT NULL,
    target BLOB NOT NULL,
    file_identity BLOB NOT NULL,
    opened INTEGER NOT NULL CHECK(opened > 0),
    PRIMARY KEY(space_id,kind,target)
) STRICT, WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS recent_source_clears (
    space_id INTEGER PRIMARY KEY REFERENCES spaces(id) ON DELETE CASCADE,
    cleared INTEGER NOT NULL CHECK(cleared > 0)
) STRICT;
";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecentSource {
    Local {
        root: Root,
        path: std::path::PathBuf,
        identity: FileIdentity,
    },
    Sftp {
        root: String,
        uri: String,
    },
}

/// Capture this at the user action, before any asynchronous verification.
pub fn recent_source_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(i64::MAX as u128) as i64
}

struct RecentSourceRow<'a> {
    kind: &'a str,
    root: &'a [u8],
    root_identity: &'a [u8],
    target: &'a [u8],
    file_identity: &'a [u8],
}

impl Store {
    /// The caller has verified the selected ordinary file against this grant.
    pub fn remember_local_source(
        &mut self,
        space: SpaceId,
        root: &Root,
        path: &Path,
        identity: FileIdentity,
    ) -> Result<()> {
        self.remember_local_source_at(space, root, path, identity, recent_source_time())
    }

    pub fn remember_local_source_at(
        &mut self,
        space: SpaceId,
        root: &Root,
        path: &Path,
        identity: FileIdentity,
        opened: i64,
    ) -> Result<()> {
        let target = absolute_path(path)?;
        let root_path = absolute_path(&root.path)?;
        if path == root.path || !path.starts_with(&root.path) {
            return Err(StoreError::RootNotAuthorized);
        }
        let mut file_identity = [0u8; 16];
        file_identity[..8].copy_from_slice(&identity.device.to_le_bytes());
        file_identity[8..].copy_from_slice(&identity.inode.to_le_bytes());
        self.remember_source(
            space,
            RecentSourceRow {
                kind: "local",
                root: root_path,
                root_identity: &root.identity,
                target,
                file_identity: &file_identity,
            },
            opened,
        )
    }

    pub fn remember_remote_source(&mut self, space: SpaceId, root: &str, uri: &str) -> Result<()> {
        self.remember_remote_source_at(space, root, uri, recent_source_time())
    }

    pub fn remember_remote_source_at(
        &mut self,
        space: SpaceId,
        root: &str,
        uri: &str,
        opened: i64,
    ) -> Result<()> {
        super::remote_sources::validate(root)?;
        super::remote_sources::validate(uri)?;
        if !remote_within(root, uri) {
            return Err(StoreError::RootNotAuthorized);
        }
        self.remember_source(
            space,
            RecentSourceRow {
                kind: "sftp",
                root: root.as_bytes(),
                root_identity: &[],
                target: uri.as_bytes(),
                file_identity: &[],
            },
            opened,
        )
    }

    fn remember_source(
        &mut self,
        space: SpaceId,
        source: RecentSourceRow<'_>,
        opened: i64,
    ) -> Result<()> {
        let RecentSourceRow {
            kind,
            root,
            root_identity,
            target,
            file_identity,
        } = source;
        if opened <= 0 {
            return Err(StoreError::Invalid("Invalid recent source time"));
        }
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let granted = match kind {
            "local" => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM roots r JOIN space_roots sr ON sr.root_id=r.id
                 WHERE sr.space_id=? AND r.path=? AND r.identity=?)",
                params![space.0,root,root_identity], |row| row.get::<_,bool>(0),
            )?,
            _ => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM remote_sources WHERE space_id=? AND CAST(uri AS BLOB)=?)",
                params![space.0,root], |row| row.get::<_,bool>(0),
            )?,
        };
        if !granted {
            return Err(StoreError::RootNotAuthorized);
        }
        let cleared: i64 = tx.query_row(
            "SELECT coalesce((SELECT cleared FROM recent_source_clears WHERE space_id=?),0)",
            [space.0],
            |row| row.get(0),
        )?;
        if opened <= cleared {
            return Ok(());
        }
        tx.execute(
            "INSERT INTO recent_sources(space_id,kind,root,root_identity,target,file_identity,opened)
             VALUES(?,?,?,?,?,?,?) ON CONFLICT(space_id,kind,target) DO UPDATE SET
             root=excluded.root,root_identity=excluded.root_identity,file_identity=excluded.file_identity,opened=excluded.opened
             WHERE excluded.opened >= recent_sources.opened",
            params![space.0,kind,root,root_identity,target,file_identity,opened],
        )?;
        tx.execute(
            "DELETE FROM recent_sources WHERE space_id=?1 AND (kind,target) NOT IN
             (SELECT kind,target FROM recent_sources WHERE space_id=?1 ORDER BY opened DESC,kind,target LIMIT ?2)",
            params![space.0, RECENT_LIMIT],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Only references whose exact source grant remains attached are returned.
    pub fn recent_sources(&self, space: SpaceId) -> Result<Vec<RecentSource>> {
        let mut query = self.0.prepare(
            "SELECT kind,root,root_identity,target,file_identity FROM recent_sources recent
             WHERE space_id=?1 AND (
              (kind='local' AND EXISTS(SELECT 1 FROM roots r JOIN space_roots sr ON sr.root_id=r.id
               WHERE sr.space_id=?1 AND r.path=recent.root AND r.identity=recent.root_identity))
              OR (kind='sftp' AND EXISTS(SELECT 1 FROM remote_sources remote
               WHERE remote.space_id=?1 AND CAST(remote.uri AS BLOB)=recent.root)))
             ORDER BY opened DESC LIMIT 8",
        )?;
        let rows = query.query_map([space.0], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        let mut result = Vec::new();
        for row in rows {
            let (kind, root, root_identity, target, identity) = row?;
            if kind == "local" {
                let Ok(raw): std::result::Result<[u8; 16], _> = identity.try_into() else {
                    continue;
                };
                result.push(RecentSource::Local {
                    root: Root {
                        path: decode_path(root),
                        identity: root_identity,
                    },
                    path: decode_path(target),
                    identity: FileIdentity {
                        device: u64::from_le_bytes(raw[..8].try_into().expect("identity word")),
                        inode: u64::from_le_bytes(raw[8..].try_into().expect("identity word")),
                    },
                });
            } else if let (Ok(root), Ok(uri)) = (String::from_utf8(root), String::from_utf8(target))
            {
                result.push(RecentSource::Sftp { root, uri });
            }
        }
        Ok(result)
    }

    pub fn clear_recent_sources(&mut self, space: SpaceId) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO recent_source_clears(space_id,cleared) VALUES(?,?)
             ON CONFLICT(space_id) DO UPDATE SET cleared=max(cleared,excluded.cleared)",
            params![space.0, recent_source_time()],
        )?;
        tx.execute("DELETE FROM recent_sources WHERE space_id=?", [space.0])?;
        tx.commit()?;
        Ok(())
    }
}

fn remote_within(root: &str, target: &str) -> bool {
    let prefix = if root.ends_with('/') {
        root.to_owned()
    } else {
        format!("{root}/")
    };
    target.starts_with(&prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    #[test]
    fn knowledge_recent_sources_deduplicate_bound_scope_and_survive_reopen() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-recent-sources-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let space = store.create_space("Review").unwrap();
        let other = store.create_space("Other").unwrap();
        let root = Root {
            path: PathBuf::from("/reports"),
            identity: vec![1; 33],
        };
        store.allow_root(space, &root.path, &root.identity).unwrap();
        let identity = FileIdentity {
            device: 1,
            inode: 4,
        };
        for number in 0..10 {
            store
                .remember_local_source(
                    space,
                    &root,
                    &root.path.join(format!("{number}.md")),
                    identity,
                )
                .unwrap();
        }
        let latest = root.path.join("9.md");
        store
            .remember_local_source(space, &root, &latest, identity)
            .unwrap();
        assert_eq!(store.recent_sources(space).unwrap().len(), 8);
        assert!(store.recent_sources(other).unwrap().is_empty());
        drop(store);
        let mut store = Store::at(&directory).unwrap();
        assert!(
            matches!(&store.recent_sources(space).unwrap()[0],RecentSource::Local{path,..} if path==&latest)
        );
        store.revoke_root(space, &root.path).unwrap();
        assert!(store.recent_sources(space).unwrap().is_empty());
        store.allow_root(space, &root.path, &[2; 33]).unwrap();
        assert!(store.recent_sources(space).unwrap().is_empty());
        let remote = "sftp://user@host/reports";
        store.add_remote_source(space, remote).unwrap();
        store
            .remember_remote_source(space, remote, "sftp://user@host/reports/report.md")
            .unwrap();
        assert!(
            store
                .remember_remote_source(space, remote, "sftp://user@host/reports-else/report.md")
                .is_err()
        );
        assert!(
            store
                .remember_remote_source(
                    space,
                    remote,
                    "sftp://user:password@host/reports/report.md"
                )
                .is_err()
        );
        assert_eq!(store.recent_sources(space).unwrap().len(), 1);
        store.remove_remote_source(space, remote).unwrap();
        assert!(store.recent_sources(space).unwrap().is_empty());
        store.clear_recent_sources(space).unwrap();
        store.add_remote_source(space, remote).unwrap();
        assert!(store.recent_sources(space).unwrap().is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recent_actions_keep_event_order_and_clear_rejects_pending_records() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-recent-order-{}",
            crate::markdown::new_id().unwrap()
        ));
        let mut store = Store::at(&directory).unwrap();
        let space = store.create_space("Review").unwrap();
        let root = Root {
            path: PathBuf::from("/reports"),
            identity: vec![1; 33],
        };
        store.allow_root(space, &root.path, &root.identity).unwrap();
        let first = root.path.join("first.md");
        let second = root.path.join("second.md");
        let identity = FileIdentity {
            device: 1,
            inode: 1,
        };
        let at = recent_source_time();
        store
            .remember_local_source_at(space, &root, &second, identity, at)
            .unwrap();
        store
            .remember_local_source_at(space, &root, &first, identity, at - 1)
            .unwrap();
        assert!(
            matches!(&store.recent_sources(space).unwrap()[0],RecentSource::Local{path,..}if path==&second)
        );
        store.clear_recent_sources(space).unwrap();
        store
            .remember_local_source_at(space, &root, &first, identity, at - 2)
            .unwrap();
        assert!(store.recent_sources(space).unwrap().is_empty());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recent_migration_and_export_keep_profile_records() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-recent-migration-{}",
            crate::markdown::new_id().unwrap()
        ));
        let store = Store::at(&directory).unwrap();
        let space = store.create_space("Review").unwrap();
        store.0.execute_batch("DROP TABLE recent_sources; DROP TABLE recent_source_clears; PRAGMA user_version=13;").unwrap();
        drop(store);
        let mut store = Store::at(&directory).unwrap();
        assert_eq!(
            store
                .0
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            super::super::SCHEMA_VERSION
        );
        assert!(store.recent_sources(space).unwrap().is_empty());
        let root = Root {
            path: PathBuf::from("/reports"),
            identity: vec![1; 33],
        };
        store.allow_root(space, &root.path, &root.identity).unwrap();
        store
            .remember_local_source(
                space,
                &root,
                &root.path.join("example.md"),
                FileIdentity {
                    device: 1,
                    inode: 2,
                },
            )
            .unwrap();
        let exported = directory.join("backup");
        store
            .export_bundle(&exported, false, &jwm_file_core::Cancellation::default())
            .unwrap();
        let manifest = fs::read_to_string(exported.join("records.jsonl")).unwrap();
        assert!(manifest.lines().any(
            |line| serde_json::from_str::<serde_json::Value>(line).unwrap()["record"]
                == "recent_source"
        ));
        fs::remove_dir_all(directory).unwrap();
    }
}
