use super::{Catalog, DocumentKey, Kind, SearchContext, TextHit, TextIndexError, check_active};
use crate::{
    store::{SearchMetadataPredicate, SpaceId, Store},
    text_index::{matches_source_binding, query::Query},
};
use jwm_content_index::MatchField;
use std::os::unix::ffi::OsStrExt;

pub(super) struct Facets<'a> {
    revision: Option<i64>,
    tags: &'a [String],
    phrases: &'a [String],
    reading: Option<SearchMetadataPredicate<'a>>,
    tagged: Option<SearchMetadataPredicate<'a>>,
    catalogs: Vec<Option<Catalog>>,
}

impl<'a> Facets<'a> {
    pub fn unfiltered(roots: usize) -> Self {
        Self {
            revision: None,
            tags: &[],
            phrases: &[],
            reading: None,
            tagged: None,
            catalogs: (0..roots).map(|_| None).collect(),
        }
    }

    pub fn new(
        store: &'a Store,
        space: SpaceId,
        query: &'a Query<'_>,
        phrases: &'a [String],
        roots: usize,
    ) -> Result<Option<Self>, TextIndexError> {
        let tags = &query.metadata.tags;
        let uses_metadata = query.filters_metadata() || !tags.is_empty();
        if !uses_metadata && phrases.is_empty() {
            return Ok(None);
        }
        let revision = uses_metadata
            .then(|| store.search_metadata_revision(space))
            .transpose()?;
        let reading = if query.filters_metadata() {
            let mut metadata = query.metadata.clone();
            metadata.tags.clear();
            Some(store.search_metadata_predicate(space, &metadata)?)
        } else {
            None
        };
        let tagged = (!tags.is_empty())
            .then(|| store.search_metadata_predicate(space, &query.metadata))
            .transpose()?;
        Ok(Some(Self {
            revision,
            tags,
            phrases,
            reading,
            tagged,
            catalogs: (0..roots).map(|_| None).collect(),
        }))
    }

    pub fn hit_at(
        &mut self,
        context: &SearchContext<'_>,
        key: &DocumentKey,
    ) -> Result<Option<TextHit>, TextIndexError> {
        check_active(context.cancel)?;
        if key
            .relative
            .as_os_str()
            .as_bytes()
            .split(|byte| *byte == b'/')
            .any(|part| part.is_empty() || matches!(part, b"." | b"..") || part.contains(&0))
        {
            return Ok(None);
        }
        let (generation, scope) = context.catalog_scope(key)?;
        let authored = Kind::of_research_path(&key.relative) == Some(Kind::Note)
            && key.relative.extension().is_some_and(|extension| {
                extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
            });
        // Markdown tags belong to the indexed source. Other kinds use the
        // space's saved tags. Both policies share the lexical facet predicates.
        let saved = if self.tagged.is_some() && !authored {
            self.tagged.as_mut()
        } else {
            self.reading.as_mut()
        };
        let binding = if let Some(predicate) = saved {
            let path = generation.root.path.join(&key.relative);
            let Some(binding) = predicate.matches_path(&path)? else {
                return Ok(None);
            };
            Some(binding)
        } else {
            None
        };
        let catalog = &mut self.catalogs[key.root];
        let catalog = match catalog {
            Some(catalog) => catalog,
            None => catalog.insert(context.open_catalog(generation)?),
        };
        let authored_tags = if authored { self.tags } else { &[] };
        let Some(hit) = catalog.research_hit_at_with_constraints(
            scope,
            &key.relative,
            authored_tags,
            self.phrases,
        )?
        else {
            return Ok(None);
        };
        if let Some(binding) = binding
            && !matches_source_binding(
                &generation.root,
                &hit,
                &binding.source_identity,
                context.cancel,
            )?
        {
            return Ok(None);
        }
        let mut hit = TextHit::from_catalog(context.space, generation.root.clone(), hit);
        if !self.tags.is_empty() {
            hit.fields.insert(MatchField::Tag);
        }
        Ok(Some(hit))
    }

    pub fn verify(&self, store: &Store, space: SpaceId) -> Result<(), TextIndexError> {
        if let Some(revision) = self.revision
            && store.search_metadata_revision(space)? != revision
        {
            return Err(TextIndexError::CursorExpired);
        }
        Ok(())
    }
}
