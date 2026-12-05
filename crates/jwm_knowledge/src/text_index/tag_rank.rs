use super::{
    Catalog, MatchField, MatchFields, Result, Root, Scope, SpaceId, Store, TextIndexError,
    check_active, matches_source_binding,
};
use jwm_content_index::{RankedResearchHit, RankedResearchRequest};
use jwm_file_core::Cancellation;
use std::{
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub(super) struct SavedTags<'a> {
    pub store: &'a Store,
    pub space: SpaceId,
    pub key: &'a str,
    pub available: bool,
    pub cancel: &'a Cancellation,
}

impl SavedTags<'_> {
    /// Merge the two bounded, disjoint tag streams up to their earlier raw
    /// continuation. Missing/stale saved paths still advance that continuation.
    pub fn page(
        &self,
        root: &Root,
        scope: &Scope,
        catalog: &Catalog,
        request: RankedResearchRequest<'_>,
    ) -> Result<(Vec<RankedResearchHit>, Option<PathBuf>)> {
        let authored = catalog
            .search_research_rank_page(scope, request)?
            .ok_or(TextIndexError::CursorExpired)?;
        let authored_after = if authored.has_more {
            Some(
                authored
                    .hits
                    .last()
                    .ok_or(TextIndexError::CursorExpired)?
                    .hit
                    .relative_path()
                    .to_path_buf(),
            )
        } else {
            None
        };
        let mut saved = Vec::new();
        let mut saved_after = None;
        if self.available {
            let candidates = self.store.exact_search_tag_paths(
                self.space,
                &root.path,
                self.key,
                request.after_relative,
                request.limit + 1,
            )?;
            let has_more = candidates.len() > request.limit;
            for (path, binding) in candidates.into_iter().take(request.limit) {
                let relative = path
                    .strip_prefix(&root.path)
                    .map_err(|_| TextIndexError::HitExpired)?;
                saved.push((relative.to_path_buf(), binding));
            }
            if has_more {
                saved_after = saved.last().map(|(relative, _)| relative.clone());
            }
        }
        let after = authored_after
            .into_iter()
            .chain(saved_after)
            .min_by(|a, b| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
        let within_batch = |path: &Path| {
            after
                .as_ref()
                .is_none_or(|after| path.as_os_str().as_bytes() <= after.as_os_str().as_bytes())
        };
        let mut hits = authored.hits;
        hits.retain(|ranked| within_batch(ranked.hit.relative_path()));
        for (relative, binding) in saved {
            if !within_batch(&relative) {
                break;
            }
            check_active(self.cancel)?;
            let Some(hit) = catalog.research_hit_for_saved_tag(scope, &relative, self.key)? else {
                continue;
            };
            if hit.is_markdown()
                || request.kind.is_some_and(|kind| hit.kind != kind)
                || !matches_source_binding(root, &hit, &binding, self.cancel)?
            {
                continue;
            }
            let mut fields = MatchFields::default();
            fields.insert(MatchField::Tag);
            hits.push(RankedResearchHit { hit, fields });
        }
        hits.sort_unstable_by(|a, b| {
            a.hit
                .relative_path()
                .as_os_str()
                .as_bytes()
                .cmp(b.hit.relative_path().as_os_str().as_bytes())
        });
        Ok((hits, after))
    }
}
