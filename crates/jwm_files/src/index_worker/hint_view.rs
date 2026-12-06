//! Isolate the non-default experiment from the production SQL cursor format.
use jwm_file_core::{
    FileKind,
    watched_name_catalogue::{WatchedNameCursor, WatchedNamePage},
};
use jwm_file_index::{self as sql, IndexError, IndexedItem};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IndexScope {
    Staged(sql::IndexScope),
    Hint(u64),
}
impl IndexScope {
    pub(super) fn staged(self) -> Result<sql::IndexScope, IndexError> {
        match self {
            Self::Staged(s) => Ok(s),
            _ => Err(IndexError::StaleScope),
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) enum SearchCursor {
    Staged(sql::SearchCursor),
    Hint(WatchedNameCursor),
}
impl SearchCursor {
    pub(super) fn staged(&self) -> Result<&sql::SearchCursor, IndexError> {
        match self {
            Self::Staged(c) => Ok(c),
            _ => Err(IndexError::StaleScope),
        }
    }
    pub(super) fn hint(&self) -> Result<&WatchedNameCursor, IndexError> {
        match self {
            Self::Hint(c) => Ok(c),
            _ => Err(IndexError::StaleScope),
        }
    }
}
#[derive(Debug, Default)]
pub(crate) struct SearchPage {
    pub paths: Vec<Vec<u8>>,
    pub items: Vec<IndexedItem>,
    pub scope: Option<IndexScope>,
    pub next: Option<SearchCursor>,
}
impl From<sql::SearchPage> for SearchPage {
    fn from(p: sql::SearchPage) -> Self {
        Self {
            paths: p.paths,
            items: p.items,
            scope: p.scope.map(IndexScope::Staged),
            next: p.next.map(SearchCursor::Staged),
        }
    }
}
impl SearchPage {
    pub(super) fn from_hint(owner: u64, p: WatchedNamePage) -> Self {
        let (paths, items) = p
            .rows
            .into_iter()
            .map(|row| {
                let kind = row.activation_kind;
                (
                    row.raw_path,
                    IndexedItem {
                        identity: row.item_identity,
                        parent_identity: row.parent_identity,
                        regular: kind == Some(FileKind::Regular),
                        directory: kind == Some(FileKind::Directory),
                    },
                )
            })
            .unzip();
        Self {
            paths,
            items,
            scope: Some(IndexScope::Hint(owner)),
            next: p.next.map(SearchCursor::Hint),
        }
    }
}
