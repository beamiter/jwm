//! Incoming links in current-space Markdown, resolved against verified files.

use super::{Result, RootState, TextHit, TextIndex, TextIndexError, check_active};
use crate::store::{ReferenceTargets, SpaceId, Store};
use jwm_content_index::{
    REFERENCE_TARGET_LIMIT, ReferenceKind, ReferenceSearchHit, SEARCH_RESULT_LIMIT,
};
use jwm_file_core::{Cancellation, PreviewError};
use jwm_markdown::references;
use std::{collections::BTreeMap, ops::Range, path::PathBuf};

#[derive(Clone, Debug)]
pub struct Backlink {
    hit: TextHit,
    document: String,
    authorization: i64,
    kind: ReferenceKind,
    id: String,
    range: Range<usize>,
}

impl Backlink {
    pub fn path(&self) -> PathBuf {
        self.hit.path()
    }

    pub fn title(&self) -> &str {
        self.hit.title()
    }
}

#[derive(Debug, Default)]
pub struct BacklinkPage {
    pub hits: Vec<Backlink>,
    pub unindexed_roots: usize,
    pub unavailable_roots: usize,
    pub has_more: bool,
}

#[derive(Debug)]
pub struct BacklinkContext {
    pub text: String,
    /// UTF-8 byte range in `text` of the visible part of the citation.
    pub selection: Range<usize>,
    /// One-based line number in the verified note.
    pub line: usize,
}

impl TextIndex {
    /// Find references to a registered document or its saved excerpts in the
    /// published catalogs of this space's attached roots. Call on a worker.
    pub fn backlinks(
        &self,
        store: &Store,
        space: SpaceId,
        document: &str,
        cancel: &Cancellation,
    ) -> Result<BacklinkPage> {
        check_active(cancel)?;
        let targets = store
            .reference_targets(space, document)?
            .ok_or(TextIndexError::RootNotAuthorized)?;
        let (authorization, roots) = store.root_authorization(space)?;
        let excerpt_ids: Vec<_> = targets.excerpts.iter().map(String::as_str).collect();
        // A root may contain another authorized root. Deduplicate the same raw
        // pathname and occurrence while keeping the result window bounded.
        let mut matched = BTreeMap::new();
        let mut page = BacklinkPage::default();
        let mut generations = Vec::with_capacity(roots.len());
        for root in &roots {
            check_active(cancel)?;
            let generation = self.root_generation(root, None)?;
            match generation.state {
                RootState::Unavailable => page.unavailable_roots += 1,
                RootState::Unindexed => page.unindexed_roots += 1,
                RootState::Indexed => {}
            }
            generations.push(generation);
        }
        for generation in &generations {
            if generation.state != RootState::Indexed {
                continue;
            }
            let root = &generation.root;
            let catalog = self
                .existing_catalog(root)?
                .ok_or(TextIndexError::CursorExpired)?;
            let scope = generation
                .scope
                .as_ref()
                .ok_or(TextIndexError::CursorExpired)?;
            let first = excerpt_ids.len().min(REFERENCE_TARGET_LIMIT);
            let batches = std::iter::once(&excerpt_ids[..first])
                .chain(excerpt_ids[first..].chunks(REFERENCE_TARGET_LIMIT));
            for (batch, ids) in batches.enumerate() {
                check_active(cancel)?;
                let alias = (batch == 0)
                    .then_some(targets.notes_id.as_deref())
                    .flatten();
                let Some(hits) =
                    catalog.research_references(scope, alias, ids, SEARCH_RESULT_LIMIT + 1)?
                else {
                    if batch != 0 || catalog.scope_at(&root.path)?.as_ref() != Some(scope) {
                        return Err(TextIndexError::CursorExpired);
                    }
                    page.unindexed_roots += 1;
                    break;
                };
                for ReferenceSearchHit {
                    hit,
                    kind,
                    id,
                    range,
                } in hits
                {
                    let backlink = Backlink {
                        hit: TextHit {
                            space,
                            root: root.clone(),
                            hit,
                        },
                        document: document.to_owned(),
                        authorization,
                        kind,
                        id,
                        range,
                    };
                    let key = (backlink.path(), backlink.range.start, backlink.range.end);
                    matched.entry(key).or_insert(backlink);
                    if matched.len() > SEARCH_RESULT_LIMIT {
                        matched.pop_last();
                        page.has_more = true;
                    }
                }
            }
        }
        for generation in &generations {
            check_active(cancel)?;
            self.root_generation(&generation.root, Some(generation))?;
        }
        check_active(cancel)?;
        if store.root_authorization(space)? != (authorization, roots)
            || store.reference_targets(space, document)?.as_ref() != Some(&targets)
        {
            return Err(TextIndexError::CursorExpired);
        }
        page.hits = matched.into_values().collect();
        Ok(page)
    }

    /// Reopen the citing revision under its authorized root and derive a
    /// bounded excerpt at the parsed occurrence. Opening does not alter it.
    pub fn backlink_context(
        &self,
        store: &Store,
        space: SpaceId,
        document: &str,
        backlink: &Backlink,
        cancel: &Cancellation,
    ) -> Result<BacklinkContext> {
        check_active(cancel)?;
        if backlink.document != document || backlink.hit.space != space {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let check_target = || {
            if store.root_authorization(space)?.0 != backlink.authorization {
                return Err(TextIndexError::HitExpired);
            }
            if !store
                .reference_targets(space, document)?
                .is_some_and(|targets| has_target(&targets, backlink.kind, &backlink.id))
            {
                return Err(TextIndexError::HitExpired);
            }
            Ok(())
        };
        check_target()?;
        let confirm = || self.confirm(store, space, &backlink.hit, cancel);
        let note = confirm()?.read_text(cancel).map_err(|error| match error {
            PreviewError::Cancelled => TextIndexError::Cancelled,
            _ => TextIndexError::HitExpired,
        })?;
        if !references::links(&note.text).iter().any(|reference| {
            reference.kind == backlink.kind
                && reference.id == backlink.id
                && reference.range == backlink.range
        }) {
            return Err(TextIndexError::HitExpired);
        }
        confirm()?;
        check_target()?;
        check_active(cancel)?;
        Ok(context(&note.text, backlink.range.clone()))
    }
}

fn has_target(targets: &ReferenceTargets, kind: ReferenceKind, id: &str) -> bool {
    match kind {
        ReferenceKind::Note => targets.notes_id.as_deref() == Some(id),
        ReferenceKind::Excerpt => targets.excerpts.iter().any(|excerpt| excerpt == id),
    }
}

fn context(text: &str, range: Range<usize>) -> BacklinkContext {
    const SURROUNDING_BYTES: usize = 240;
    const SELECTED_BYTES: usize = 512;
    let start = text.ceil_char_boundary(range.start.saturating_sub(SURROUNDING_BYTES));
    let last_selected = text.floor_char_boundary(range.end.min(range.start + SELECTED_BYTES));
    let end = text.floor_char_boundary((last_selected + SURROUNDING_BYTES).min(text.len()));
    let line = text.as_bytes()[..range.start]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1;
    BacklinkContext {
        text: text[start..end].to_owned(),
        selection: range.start - start..last_selected - start,
        line,
    }
}
