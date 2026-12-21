//! A query owns a frozen predicate. Cursor continuations must use the very
//! same observation (including the tag snapshot and the clock reading).
use crate::{SearchKind, decode_modified};
use jwm_file_core::NameQuery;
use rusqlite::{Connection, functions::FunctionFlags};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

type Predicate = dyn Fn(&Path, Option<u64>, Option<SystemTime>) -> bool + Send + Sync;

#[derive(Clone, Default)]
pub struct SearchFilter {
    pub(crate) kind: SearchKind,
    predicate: Option<Arc<Predicate>>,
}

impl std::fmt::Debug for SearchFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchFilter")
            .field("kind", &self.kind)
            .field("has_predicate", &self.predicate.is_some())
            .finish()
    }
}

impl From<SearchKind> for SearchFilter {
    fn from(kind: SearchKind) -> Self {
        Self {
            kind,
            predicate: None,
        }
    }
}

impl SearchFilter {
    /// Match native relative paths and metadata captured by the same walk.
    /// The predicate must be pure and bounded. No live filesystem lookups.
    /// Pass clones to subsequent page requests.
    pub fn matching(
        kind: SearchKind,
        predicate: impl Fn(&Path, Option<u64>, Option<SystemTime>) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            predicate: Some(Arc::new(predicate)),
        }
    }

    /// Plan a Files search once before the first page. Keep this pair for
    /// cursor continuations. Existing literal-only callers remain unchanged.
    pub fn with_name_search(self, text: &str) -> (String, Self) {
        let Some((anchor, query)) = NameQuery::parse_search(text) else {
            return (text.to_owned(), self);
        };
        if !query.has_conditions() {
            return (anchor.to_owned(), self);
        }
        let combined = Self::matching(self.kind, move |path, bytes, modified| {
            path.file_name()
                .is_some_and(|name| query.matches_name(name))
                && self
                    .predicate
                    .as_ref()
                    .is_none_or(|check| check(path, bytes, modified))
        });
        (anchor.to_owned(), combined)
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.kind == other.kind
            && match (&self.predicate, &other.predicate) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }

    pub(crate) fn active(&self) -> bool {
        self.kind != SearchKind::Any || self.predicate.is_some()
    }

    pub(crate) fn metadata_sql(&self) -> &'static str {
        if self.predicate.is_some() {
            " AND jwm_matches(raw_key,bytes,mtime_sec,mtime_nsec)"
        } else {
            ""
        }
    }

    // Install only for this statement group on the owning connection.
    // Always release the snapshot, including on interruption and SQL error.
    pub(crate) fn with_predicate<T>(
        &self,
        db: &Connection,
        read: impl FnOnce() -> Result<T, crate::IndexError>,
    ) -> Result<T, crate::IndexError> {
        let Some(predicate) = self.predicate.clone() else {
            return read();
        };
        db.create_scalar_function(
            "jwm_matches",
            4,
            FunctionFlags::SQLITE_UTF8
                | FunctionFlags::SQLITE_DETERMINISTIC
                | FunctionFlags::SQLITE_DIRECTONLY,
            move |ctx| {
                let key = ctx
                    .get_raw(0)
                    .as_blob()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok(predicate(
                    Path::new(OsStr::from_bytes(key)),
                    ctx.get::<Option<i64>>(1)?
                        .and_then(|n| u64::try_from(n).ok()),
                    decode_modified(ctx.get(2)?, ctx.get(3)?),
                ))
            },
        )?;
        let result = read();
        db.remove_function("jwm_matches", 4)?;
        result
    }
}
