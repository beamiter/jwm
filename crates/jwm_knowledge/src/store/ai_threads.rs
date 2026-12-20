//! Durable multi-turn AI research threads and cited messages per Knowledge space.

use super::{Result, SpaceId, Store, StoreError};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const SCHEMA_V17: &str = "
CREATE TABLE IF NOT EXISTS ai_threads (
    id INTEGER PRIMARY KEY,
    space_id INTEGER NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    scope_kind TEXT NOT NULL DEFAULT 'space'
        CHECK (scope_kind IN ('space', 'collection', 'document', 'search')),
    scope_ref TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS ai_threads_space_updated
    ON ai_threads(space_id, updated_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS ai_messages (
    id INTEGER PRIMARY KEY,
    thread_id INTEGER NOT NULL REFERENCES ai_threads(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
    content TEXT NOT NULL,
    citations_json TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS ai_messages_thread_id
    ON ai_messages(thread_id, id ASC);
";

const MAX_THREADS_PER_SPACE: usize = 64;
const MAX_MESSAGES_PER_THREAD: usize = 200;
const MAX_TITLE_BYTES: usize = 160;
const MAX_CONTENT_BYTES: usize = 64 * 1024;
const MAX_CITATIONS_JSON_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AiThreadId(pub i64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AiScopeKind {
    Space,
    Collection,
    Document,
    Search,
}

impl AiScopeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Space => "space",
            Self::Collection => "collection",
            Self::Document => "document",
            Self::Search => "search",
        }
    }

    pub fn parse_scope(raw: &str) -> Self {
        match raw {
            "collection" => Self::Collection,
            "document" => Self::Document,
            "search" => Self::Search,
            _ => Self::Space,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AiCitationRecord {
    pub id: u32,
    pub root: PathBuf,
    pub relative: PathBuf,
    pub page: Option<u32>,
    pub start: usize,
    pub end: usize,
    pub snippet: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiThread {
    pub id: AiThreadId,
    pub space: SpaceId,
    pub title: String,
    pub scope_kind: AiScopeKind,
    pub scope_ref: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AiMessage {
    pub id: i64,
    pub thread_id: AiThreadId,
    pub role: String,
    pub content: String,
    pub citations: Vec<AiCitationRecord>,
    pub created_at: i64,
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn clean_title(raw: &str) -> String {
    let single_line: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = single_line.trim();
    if trimmed.is_empty() {
        return "新研究会话".to_owned();
    }
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > MAX_TITLE_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

impl Store {
    /// Create a persistent AI research thread inside `space`.
    pub fn create_ai_thread(
        &self,
        space: SpaceId,
        title: &str,
        scope_kind: AiScopeKind,
        scope_ref: &str,
    ) -> Result<AiThreadId> {
        let now = unix_now();
        let title = clean_title(title);
        let scope_ref: String = scope_ref.chars().take(256).collect();
        self.0.execute(
            "INSERT INTO ai_threads(space_id, title, scope_kind, scope_ref, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![space.0, title, scope_kind.as_str(), scope_ref, now, now],
        )?;
        Ok(AiThreadId(self.0.last_insert_rowid()))
    }

    /// List recent AI research threads in `space`, newest updated first.
    pub fn ai_threads(&self, space: SpaceId) -> Result<Vec<AiThread>> {
        let mut stmt = self.0.prepare(
            "SELECT id, title, scope_kind, scope_ref, created_at, updated_at
             FROM ai_threads
             WHERE space_id = ?
             ORDER BY updated_at DESC, id DESC
             LIMIT ?",
        )?;
        let rows = stmt.query_map(params![space.0, MAX_THREADS_PER_SPACE as i64], |row| {
            let scope_raw: String = row.get(2)?;
            Ok(AiThread {
                id: AiThreadId(row.get(0)?),
                space,
                title: row.get(1)?,
                scope_kind: AiScopeKind::parse_scope(&scope_raw),
                scope_ref: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Rename an existing AI research thread in `space`.
    pub fn rename_ai_thread(
        &self,
        space: SpaceId,
        thread_id: AiThreadId,
        title: &str,
    ) -> Result<bool> {
        let title = clean_title(title);
        let changed = self.0.execute(
            "UPDATE ai_threads SET title = ?, updated_at = ?
             WHERE id = ? AND space_id = ?",
            params![title, unix_now(), thread_id.0, space.0],
        )?;
        Ok(changed > 0)
    }

    /// Delete an AI research thread and all of its messages.
    pub fn delete_ai_thread(&self, space: SpaceId, thread_id: AiThreadId) -> Result<bool> {
        let changed = self.0.execute(
            "DELETE FROM ai_threads WHERE id = ? AND space_id = ?",
            params![thread_id.0, space.0],
        )?;
        Ok(changed > 0)
    }

    /// Append a user or assistant message (with optional structured citations) to a thread.
    pub fn append_ai_message(
        &self,
        space: SpaceId,
        thread_id: AiThreadId,
        role: &str,
        content: &str,
        citations: &[AiCitationRecord],
    ) -> Result<i64> {
        if !matches!(role, "user" | "assistant") {
            return Err(StoreError::Invalid(
                "AI message role must be user or assistant",
            ));
        }
        let exists = self
            .0
            .query_row(
                "SELECT 1 FROM ai_threads WHERE id = ? AND space_id = ?",
                params![thread_id.0, space.0],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Err(StoreError::Invalid("AI thread does not belong to space"));
        }
        let mut bounded_content = String::new();
        for ch in content.chars() {
            if bounded_content.len() + ch.len_utf8() > MAX_CONTENT_BYTES {
                break;
            }
            bounded_content.push(ch);
        }
        let mut citations_json =
            serde_json::to_string(citations).unwrap_or_else(|_| "[]".to_owned());
        if citations_json.len() > MAX_CITATIONS_JSON_BYTES {
            citations_json = "[]".to_owned();
        }
        let now = unix_now();
        self.0.execute(
            "INSERT INTO ai_messages(thread_id, role, content, citations_json, created_at)
             VALUES (?, ?, ?, ?, ?)",
            params![thread_id.0, role, bounded_content, citations_json, now],
        )?;
        let msg_id = self.0.last_insert_rowid();
        self.0.execute(
            "UPDATE ai_threads SET updated_at = ? WHERE id = ? AND space_id = ?",
            params![now, thread_id.0, space.0],
        )?;
        Ok(msg_id)
    }

    /// Load persisted messages for `thread_id` in chronological order.
    pub fn ai_messages(&self, space: SpaceId, thread_id: AiThreadId) -> Result<Vec<AiMessage>> {
        let mut stmt = self.0.prepare(
            "SELECT m.id, m.role, m.content, m.citations_json, m.created_at
             FROM ai_messages m
             JOIN ai_threads t ON t.id = m.thread_id
             WHERE m.thread_id = ? AND t.space_id = ?
             ORDER BY m.id ASC
             LIMIT ?",
        )?;
        let rows = stmt.query_map(
            params![thread_id.0, space.0, MAX_MESSAGES_PER_THREAD as i64],
            |row| {
                let raw_json: String = row.get(3)?;
                let citations =
                    serde_json::from_str::<Vec<AiCitationRecord>>(&raw_json).unwrap_or_default();
                Ok(AiMessage {
                    id: row.get(0)?,
                    thread_id,
                    role: row.get(1)?,
                    content: row.get(2)?,
                    citations,
                    created_at: row.get(4)?,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown;
    use std::fs;

    #[test]
    fn migrates_v16_and_persists_ai_threads_with_citations() {
        let dir = std::env::temp_dir().join(format!(
            "jwm-ai-threads-test-{}",
            markdown::new_id().unwrap()
        ));
        let store = Store::at(&dir).unwrap();
        // Simulate a v16 database upgrading to v17
        store
            .0
            .execute_batch("DROP TABLE ai_messages; DROP TABLE ai_threads; PRAGMA user_version=16;")
            .unwrap();
        drop(store);

        let store = Store::at(&dir).unwrap();
        let version: i64 = store
            .0
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, super::super::SCHEMA_VERSION);

        let space = store.create_space("Research").unwrap();
        let tid = store
            .create_ai_thread(space, "Transformer 对比", AiScopeKind::Space, "")
            .unwrap();
        let citation = AiCitationRecord {
            id: 1,
            root: PathBuf::from("/tmp/root"),
            relative: PathBuf::from("paper.pdf"),
            page: Some(3),
            start: 120,
            end: 260,
            snippet: "Attention is all you need".into(),
        };
        store
            .append_ai_message(space, tid, "user", "核心结论是什么？", &[])
            .unwrap();
        store
            .append_ai_message(
                space,
                tid,
                "assistant",
                "核心结论见 [1]。",
                std::slice::from_ref(&citation),
            )
            .unwrap();

        let threads = store.ai_threads(space).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].title, "Transformer 对比");
        assert_eq!(threads[0].scope_kind, AiScopeKind::Space);

        let msgs = store.ai_messages(space, tid).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].citations, vec![citation]);

        assert!(store.rename_ai_thread(space, tid, "已重命名").unwrap());
        assert_eq!(store.ai_threads(space).unwrap()[0].title, "已重命名");
        assert!(store.delete_ai_thread(space, tid).unwrap());
        assert!(store.ai_threads(space).unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
