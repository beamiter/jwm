use super::*;
use jwm_file_core::{display_contains, fold_display_query};
use rusqlite::functions::FunctionFlags;
use std::borrow::Cow;

pub(super) fn register_display_predicate(connection: &Connection) -> rusqlite::Result<()> {
    connection.create_scalar_function(
        "jwm_display_contains",
        2,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |context| {
            let label = context
                .get_raw(0)
                .as_str()
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            let query = context
                .get_raw(1)
                .as_str()
                .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
            Ok(display_contains(label, query))
        },
    )
}

/// Negative prefilter for the one- and two-scalar substring scan. Each bit
/// records the low 16 bits of a scalar present in a stored folded basename.
/// Collisions between Unicode planes, revoked roots, deletions and rollbacks
/// can only leave extra bits set. Every potential match still goes through SQL.
pub(super) struct CharacterSet([u64; 1024]);

impl Default for CharacterSet {
    fn default() -> Self {
        Self([0; 1024])
    }
}

impl CharacterSet {
    fn bit(ch: char) -> (usize, u64) {
        let slot = ch as usize & 0xffff;
        (slot / 64, 1 << (slot % 64))
    }

    pub(super) fn observe(&mut self, folded: &str) {
        for ch in folded.chars() {
            let (word, mask) = Self::bit(ch);
            self.0[word] |= mask;
        }
    }

    fn may_contain(&self, folded: &str) -> bool {
        folded.chars().all(|ch| {
            let (word, mask) = Self::bit(ch);
            self.0[word] & mask != 0
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SearchOrder {
    #[default]
    Path,
    Relevance,
}

/// Match only the observed native entry kind. Symbolic links remain in Any.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SearchKind {
    #[default]
    Any,
    Regular,
    Directory,
}

impl SearchKind {
    fn predicate(self) -> &'static str {
        match self {
            Self::Any => "",
            Self::Regular => " AND regular=1",
            Self::Directory => " AND directory=1",
        }
    }
}

fn filtered_sql<'a>(sql: &'a str, filter: &SearchFilter) -> Cow<'a, str> {
    if !filter.active() {
        return Cow::Borrowed(sql);
    }
    // Keep the dense probe's inner raw-candidate budget unchanged. Filtering
    // belongs before the outer page limit, so a sparse typed prefix can fall
    // back to FTS from the original cursor. Any retains the original SQL.
    let (before_order, order) = sql
        .rsplit_once(" ORDER BY")
        .expect("fixed page SQL includes ORDER BY");
    Cow::Owned(format!(
        "{before_order}{}{} ORDER BY{order}",
        filter.kind.predicate(),
        filter.metadata_sql()
    ))
}

const SHORT_PATH_SQL: &str =
    "SELECT raw_key,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec FROM entries WHERE root_id=?1
    AND instr(folded,?2)>0 AND raw_key>?3 ORDER BY raw_key LIMIT ?4";

const SHORT_ESCAPE_PATH_SQL: &str =
    "SELECT raw_key,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec FROM entries WHERE root_id=?1
    AND instr(folded,?2)>0 AND jwm_display_contains(folded,?2) AND raw_key>?3 ORDER BY raw_key LIMIT ?4";

// Stop the raw-order probe after a fixed number of *candidates*, even on a
// miss. For dense terms it produces the exact first page without sorting the
// full posting list. An insufficient prefix must fall back at the original key.
const DENSE_PROBE_SQL: &str = "WITH prefix AS MATERIALIZED (
    SELECT raw_key,folded,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec FROM entries WHERE root_id=?1 AND raw_key>?3 ORDER BY raw_key LIMIT 256)
    SELECT raw_key,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec FROM prefix WHERE instr(folded,?2)>0 ORDER BY raw_key LIMIT ?4";

const DENSE_ESCAPE_PROBE_SQL: &str = "WITH prefix AS MATERIALIZED (
    SELECT raw_key,folded,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec FROM entries WHERE root_id=?1 AND raw_key>?3 ORDER BY raw_key LIMIT 256)
    SELECT raw_key,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec FROM prefix
    WHERE instr(folded,?2)>0 AND jwm_display_contains(folded,?2) ORDER BY raw_key LIMIT ?4";

const TRIGRAM_ESCAPE_PAGE_SQL: &str =
    "SELECT e.raw_key,e.item_identity,e.parent_identity,e.regular,e.directory,e.bytes,e.mtime_sec,e.mtime_nsec FROM names
    CROSS JOIN entries e ON e.id=names.rowid JOIN roots r ON r.id=e.root_id
    WHERE r.id=?1 AND r.enabled AND names MATCH ?2 AND e.raw_key>?3
    AND jwm_display_contains(e.folded,?5) ORDER BY e.raw_key LIMIT ?4";

fn path_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
    Ok(Hit {
        raw: row.get(0)?,
        item: read_item(row)?,
        tier: 0,
        depth: 0,
    })
}

struct Hit {
    raw: Vec<u8>,
    item: IndexedItem,
    tier: i64,
    depth: i64,
}

impl NameIndex {
    /// The callback belongs only to this read. A late cancellation cannot
    /// interrupt a subsequent query or the transaction which publishes changes.
    pub fn query_page(
        &mut self,
        id: i64,
        scope: IndexScope,
        literal: &str,
        cursor: Option<&SearchCursor>,
        order: SearchOrder,
        cancel: &Cancellation,
    ) -> Result<SearchPage, IndexError> {
        self.query_page_filtered(id, scope, literal, cursor, order, SearchKind::Any, cancel)
    }

    /// Apply all conditions before ranking and the page limit. An empty
    /// literal is accepted only with an active filter. Keep a clone of the
    /// filter for continuation requests so the observation cannot drift.
    #[allow(clippy::too_many_arguments)]
    pub fn query_page_filtered(
        &mut self,
        id: i64,
        scope: IndexScope,
        literal: &str,
        cursor: Option<&SearchCursor>,
        order: SearchOrder,
        filter: impl Into<SearchFilter>,
        cancel: &Cancellation,
    ) -> Result<SearchPage, IndexError> {
        let filter = filter.into();
        self.interruptible(cancel, |index| {
            filter.with_predicate(&index.connection, || {
                index.ordered_page(id, scope, literal, cursor, order, &filter)
            })
        })
    }

    fn interruptible<T>(
        &mut self,
        cancel: &Cancellation,
        read: impl FnOnce(&Self) -> Result<T, IndexError>,
    ) -> Result<T, IndexError> {
        cancel.check().map_err(IndexError::Walk)?;
        let token = cancel.clone();
        self.connection
            .progress_handler(1000, Some(move || token.check().is_err()))?;
        let result = read(self);
        self.connection.progress_handler(0, None::<fn() -> bool>)?;
        cancel.check().map_err(IndexError::Walk)?;
        result
    }

    pub(super) fn ordered_page(
        &self,
        id: i64,
        scope: IndexScope,
        literal: &str,
        cursor: Option<&SearchCursor>,
        order: SearchOrder,
        filter: &SearchFilter,
    ) -> Result<SearchPage, IndexError> {
        self.completed_root(id, scope)?;
        if cursor.is_some_and(|c| {
            c.root_id != id
                || c.scope != scope
                || c.literal != literal
                || c.order != order
                || !c.filter.same(filter)
        }) {
            return Err(IndexError::StaleScope);
        }
        if (literal.is_empty() && !filter.active())
            || literal.len() > MAX_QUERY_BYTES
            || literal.contains('\0')
        {
            return Ok(SearchPage {
                scope: Some(scope),
                ..Default::default()
            });
        }
        let folded = fold_display_query(literal);
        let size = folded.chars().count();
        if size < 3 && !self.characters.may_contain(&folded) {
            return Ok(SearchPage {
                scope: Some(scope),
                ..Default::default()
            });
        }
        let phrase = (self.trigrams_ready && size >= 3)
            .then(|| format!("\"{}\"", folded.replace('"', "\"\"")));
        let after = cursor.map_or(&[][..], |c| c.after.as_slice());
        let mut hits = match order {
            SearchOrder::Path => self.path_hits(id, after, &folded, phrase.as_deref(), filter)?,
            SearchOrder::Relevance => {
                self.ranked_hits(id, cursor, &folded, phrase.as_deref(), filter)?
            }
        };
        let next = if hits.len() > PAGE_SIZE {
            hits.truncate(PAGE_SIZE);
            hits.last().map(|last| SearchCursor {
                root_id: id,
                scope,
                literal: literal.to_owned(),
                order,
                filter: filter.clone(),
                tier: last.tier,
                depth: last.depth,
                after: last.raw.clone(),
            })
        } else {
            None
        };
        Ok(SearchPage {
            items: hits.iter().map(|hit| hit.item).collect(),
            paths: hits.into_iter().map(|hit| hit.raw).collect(),
            scope: Some(scope),
            next,
        })
    }

    fn path_hits(
        &self,
        id: i64,
        after: &[u8],
        folded: &str,
        phrase: Option<&str>,
        filter: &SearchFilter,
    ) -> Result<Vec<Hit>, IndexError> {
        let query = |sql: &str, term: &str| {
            let sql = filtered_sql(sql, filter);
            let mut stmt = self.connection.prepare_cached(&sql)?;
            stmt.query_map(params![id, term, after, (PAGE_SIZE + 1) as i64], path_hit)?
                .collect::<Result<Vec<_>, rusqlite::Error>>()
        };
        let escaped = folded.starts_with('\\');
        let Some(phrase) = phrase else {
            return Ok(query(
                if escaped {
                    SHORT_ESCAPE_PATH_SQL
                } else {
                    SHORT_PATH_SQL
                },
                folded,
            )?);
        };
        let prefix = query(
            if escaped {
                DENSE_ESCAPE_PROBE_SQL
            } else {
                DENSE_PROBE_SQL
            },
            folded,
        )?;
        if prefix.len() > PAGE_SIZE {
            return Ok(prefix);
        }
        if escaped {
            let sql = filtered_sql(TRIGRAM_ESCAPE_PAGE_SQL, filter);
            let mut stmt = self.connection.prepare_cached(&sql)?;
            return Ok(stmt
                .query_map(
                    params![id, phrase, after, (PAGE_SIZE + 1) as i64, folded],
                    path_hit,
                )?
                .collect::<Result<Vec<_>, rusqlite::Error>>()?);
        }
        Ok(query(TRIGRAM_PAGE_SQL, phrase)?)
    }

    fn ranked_hits(
        &self,
        id: i64,
        cursor: Option<&SearchCursor>,
        folded: &str,
        phrase: Option<&str>,
        filter: &SearchFilter,
    ) -> Result<Vec<Hit>, IndexError> {
        let candidates = if phrase.is_some() {
            "FROM names CROSS JOIN entries e ON e.id=names.rowid WHERE e.root_id=?1 AND names MATCH ?3"
        } else {
            "FROM entries e WHERE e.root_id=?1 AND instr(e.folded,?3)>0"
        };
        let exact = if folded.starts_with('\\') {
            " AND jwm_display_contains(e.folded,?2)"
        } else {
            ""
        };
        let sql = format!(
            "WITH ranked AS (SELECT e.raw_key,e.item_identity,e.parent_identity,e.regular,e.directory,e.bytes,e.mtime_sec,e.mtime_nsec,e.depth, CASE WHEN e.folded=?2 THEN 0
             WHEN instr(e.folded,?2)=1 THEN 1 ELSE 2 END AS tier {candidates}{exact}{kind_predicate}{metadata_predicate})
             SELECT raw_key,item_identity,parent_identity,regular,directory,bytes,mtime_sec,mtime_nsec,tier,depth FROM ranked WHERE (tier,depth,raw_key)>(?4,?5,?6)
             ORDER BY tier,depth,raw_key LIMIT ?7",
            kind_predicate = filter.kind.predicate(),
            metadata_predicate = filter.metadata_sql(),
        );
        let after = cursor.map_or(&[][..], |c| c.after.as_slice());
        let mut stmt = self.connection.prepare_cached(&sql)?;
        let rows = stmt.query_map(
            params![
                id,
                folded,
                phrase.unwrap_or(folded),
                cursor.map_or(-1, |c| c.tier),
                cursor.map_or(0, |c| c.depth),
                after,
                (PAGE_SIZE + 1) as i64
            ],
            |r| {
                Ok(Hit {
                    raw: r.get(0)?,
                    item: read_item(r)?,
                    tier: r.get(8)?,
                    depth: r.get(9)?,
                })
            },
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_filter_is_conservative_across_unicode_planes_and_folding() {
        let mut chars = CharacterSet::default();
        assert!(!chars.may_contain("乙"));
        chars.observe("İ".to_lowercase().as_str());
        assert!(chars.may_contain("i\u{0307}"));
        chars.observe("q");
        assert!(chars.may_contain("\u{10071}"));
        assert!(!chars.may_contain("q乙"));
    }

    #[test]
    fn cancellation_exits_the_running_statement_and_releases_hook() {
        let mut index = NameIndex::memory().unwrap();
        let token = Cancellation::default();
        let result =
            index.interruptible(&token, |active| {
                token.cancel();
                let statement = active.connection.query_row(
                "WITH RECURSIVE nums(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM nums WHERE n<50000)
                 SELECT sum(n) FROM nums", [], |r| r.get::<_, i64>(0),
            );
                assert!(
                    matches!(statement, Err(rusqlite::Error::SqliteFailure(ref err, _))
                if err.code == rusqlite::ErrorCode::OperationInterrupted)
                );
                Ok(())
            });
        assert!(matches!(
            result,
            Err(IndexError::Walk(ListError::Cancelled))
        ));
        assert!(index.connection.execute_batch(
            "WITH RECURSIVE nums(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM nums WHERE n<5000)
             SELECT sum(n) FROM nums"
        ).is_ok());
    }
}
