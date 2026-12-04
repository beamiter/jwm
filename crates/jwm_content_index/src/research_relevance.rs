//! Indexed name candidates and match-field explanations for research search.

use super::{
    HIT_COLUMNS, Hit, Kind, RELEVANCE_EXTRACTOR_REVISION, Result, SEARCH_QUERY_MAX_BYTES,
    SEARCH_RESULT_LIMIT, Scope, SearchMode, Store, TagFilter, append_tag_checks,
    folded_search_text, hit, normalized_tags, research_terms,
};
use jwm_file_core::display_native_name;
use rusqlite::{params, params_from_iter, types::Value};
use std::{os::unix::ffi::OsStrExt, path::Path};

/// Search ranks are disjoint and ordered strongest first. Within each rank,
/// hits are ordered by the raw relative path.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(i64)]
pub enum ResearchRank {
    ExactTitle = 1,
    ExactFilename = 2,
    Lexical = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatchField {
    Title,
    Filename,
    Path,
    Body,
    Tag,
    Detail,
}

/// Fields with a witnessed match. A match can be one of several query terms,
/// so multiple fields can explain how the complete lexical query matched.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MatchFields(u8);

impl MatchFields {
    pub fn contains(self, field: MatchField) -> bool {
        self.0 & (1 << field as u8) != 0
    }

    /// Record a field match confirmed by the caller's own metadata.
    pub fn insert(&mut self, field: MatchField) {
        self.0 |= 1 << field as u8;
    }

    pub fn iter(self) -> impl Iterator<Item = MatchField> {
        [
            MatchField::Title,
            MatchField::Filename,
            MatchField::Path,
            MatchField::Body,
            MatchField::Tag,
            MatchField::Detail,
        ]
        .into_iter()
        .filter(move |field| self.contains(*field))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RankedResearchRequest<'a> {
    pub query: &'a str,
    pub kind: Option<Kind>,
    pub tags: &'a [String],
    /// Also return non-Markdown candidates for the caller's own tag checks.
    pub include_non_markdown: bool,
    pub rank: ResearchRank,
    /// Exclusive continuation within the requested rank, ordered as raw bytes.
    pub after_relative: Option<&'a Path>,
    pub limit: usize,
}

#[derive(Debug)]
pub struct RankedResearchHit {
    pub hit: Hit,
    pub fields: MatchFields,
}

#[derive(Debug, Default)]
pub struct RankedResearchPage {
    pub hits: Vec<RankedResearchHit>,
    pub has_more: bool,
}

pub(super) struct NameKey {
    pub field: ResearchRank,
    pub key: String,
}

fn normalized(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub(super) fn name_keys(relative: &Path, source_title: &str) -> Vec<NameKey> {
    let mut keys = Vec::with_capacity(3);
    let title = normalized(source_title);
    if !title.is_empty() && title.len() <= SEARCH_QUERY_MAX_BYTES * 3 {
        keys.push(NameKey {
            field: ResearchRank::ExactTitle,
            key: title,
        });
    }
    let filename = normalized(&display_native_name(
        relative.file_name().unwrap_or_default(),
    ));
    let stem = normalized(&display_native_name(
        relative.file_stem().unwrap_or_default(),
    ));
    if !stem.is_empty() && stem != filename {
        keys.push(NameKey {
            field: ResearchRank::ExactFilename,
            key: stem,
        });
    }
    if !filename.is_empty() {
        keys.push(NameKey {
            field: ResearchRank::ExactFilename,
            key: filename,
        });
    }
    keys
}

pub(super) fn append_name_exclusion(sql: &mut String, args: &mut Vec<Value>, key: Option<&str>) {
    if let Some(key) = key {
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM research_name_keys k JOIN research_key_sets ks
                               ON ks.document_id=k.document_id AND ks.file_version=d.version
                               WHERE k.document_id=d.id AND k.key=?)",
        );
        args.push(Value::Text(key.into()));
    }
}

impl Store {
    /// A live scope reports whether exact-name ranks have been rebuilt.
    /// Lexical search remains available on older indexed scopes.
    pub fn research_relevance_current(&self, scope: &Scope) -> Result<Option<bool>> {
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        let current = self.relevance_current(scope)?;
        Ok(self.scope_current(scope)?.then_some(current))
    }

    fn relevance_current(&self, scope: &Scope) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM research_relevance_roots
             WHERE root_id=? AND generation=? AND extractor_version=?)",
            params![scope.id, scope.generation, RELEVANCE_EXTRACTOR_REVISION],
            |row| row.get(0),
        )?)
    }

    /// Read one rank in an exact research generation. Check higher ranks first
    /// to assemble a ranked page. An absent page means the scope expired or
    /// requested authored tag metadata requires a research rebuild.
    pub fn search_research_rank_page(
        &self,
        scope: &Scope,
        request: RankedResearchRequest<'_>,
    ) -> Result<Option<RankedResearchPage>> {
        if !(1..=SEARCH_RESULT_LIMIT).contains(&request.limit) {
            return Err("Invalid content search page size".into());
        }
        if request.query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err("Content query is longer than 256 bytes".into());
        }
        let mut filter = TagFilter {
            tags: request.tags,
            include_non_markdown: request.include_non_markdown,
        };
        let tags = normalized_tags(request.kind, filter)?;
        filter.tags = &tags;
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        if !tags.is_empty() {
            if request.kind.is_some_and(|kind| kind != Kind::Note) {
                return Ok(Some(RankedResearchPage::default()));
            }
            if !self.authored_metadata_current(scope)? {
                return Ok(None);
            }
        }

        let terms = research_terms(request.query);
        let key = normalized(&terms.join(" "));
        let exact_available = !key.is_empty() && self.relevance_current(scope)?;
        let (hits, has_more) = if request.rank == ResearchRank::Lexical {
            let exclude_exact_key = if exact_available && self.has_exact_names(scope, &key)? {
                Some(key.as_str())
            } else {
                None
            };
            self.search_hits(
                request.query,
                request.kind,
                Some(std::slice::from_ref(scope)),
                request
                    .after_relative
                    .map(|relative| (scope.root.path.as_path(), relative)),
                request.limit,
                SearchMode::Research {
                    filter,
                    exclude_exact_key,
                },
            )?
        } else if exact_available {
            self.exact_name_hits(scope, request, &key, filter)?
        } else {
            (Vec::new(), false)
        };
        let hits = self.explain_matches(hits, &terms, request.rank, !tags.is_empty())?;
        Ok(self
            .scope_current(scope)?
            .then_some(RankedResearchPage { hits, has_more }))
    }

    fn has_exact_names(&self, scope: &Scope, key: &str) -> Result<bool> {
        Ok(self
            .0
            .prepare(
                "SELECT EXISTS(SELECT 1 FROM research_name_keys
             WHERE root_id=? AND field IN (1,2) AND key=?)",
            )?
            .query_row(params![scope.id, key], |row| row.get(0))?)
    }

    fn exact_name_hits(
        &self,
        scope: &Scope,
        request: RankedResearchRequest<'_>,
        key: &str,
        filter: TagFilter<'_>,
    ) -> Result<(Vec<Hit>, bool)> {
        let mut sql = format!(
            "SELECT {HIT_COLUMNS} FROM research_name_keys n
             CROSS JOIN docs d ON d.id=n.document_id
             JOIN research_key_sets ks ON ks.document_id=d.id AND ks.file_version=d.version
             JOIN roots r ON r.id=d.root_id LEFT JOIN research_pdf p ON p.document_id=d.id
             WHERE n.root_id=? AND n.field=? AND n.key=? AND n.relative>?
               AND d.root_id=n.root_id AND d.relative=n.relative
               AND r.incarnation=? AND r.generation=?
               AND NOT EXISTS (SELECT 1 FROM research_work w
                               WHERE w.root_id=d.root_id AND w.relative=d.relative)"
        );
        let mut args = vec![
            Value::Integer(scope.id),
            Value::Integer(request.rank as i64),
            Value::Text(key.into()),
            Value::Blob(
                request
                    .after_relative
                    .map_or_else(Vec::new, |path| path.as_os_str().as_bytes().into()),
            ),
            Value::Blob(scope.incarnation.to_vec()),
            Value::Integer(scope.generation),
        ];
        if let Some(kind) = request.kind {
            sql.push_str(" AND d.kind=?");
            args.push(Value::Integer(kind as i64));
        }
        if request.rank == ResearchRank::ExactFilename {
            sql.push_str(
                " AND NOT EXISTS (SELECT 1 FROM research_name_keys t
                                   WHERE t.document_id=d.id AND t.field=1 AND t.key=?)",
            );
            args.push(Value::Text(key.into()));
        }
        append_tag_checks(&mut sql, &mut args, filter, false);
        sql.push_str(" ORDER BY n.relative LIMIT ?");
        args.push(Value::Integer((request.limit + 1) as i64));
        let mut hits = self
            .0
            .prepare(&sql)?
            .query_map(params_from_iter(args), hit)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = hits.len() > request.limit;
        hits.truncate(request.limit);
        Ok((hits, has_more))
    }

    fn explain_matches(
        &self,
        hits: Vec<Hit>,
        terms: &[String],
        rank: ResearchRank,
        authored_tags: bool,
    ) -> Result<Vec<RankedResearchHit>> {
        if terms.is_empty() || hits.is_empty() {
            return Ok(hits
                .into_iter()
                .map(|hit| {
                    let fields = tag_match(&hit, authored_tags);
                    RankedResearchHit { hit, fields }
                })
                .collect());
        }
        let mut explain = self.0.prepare(
            "SELECT d.folded,EXISTS(SELECT 1 FROM research_name_keys n
                       JOIN research_key_sets k ON k.document_id=n.document_id AND k.file_version=d.version
                       WHERE n.document_id=d.id AND n.field=1)
             FROM docs d WHERE d.id=? AND d.version=?",
        )?;
        hits.into_iter()
            .map(|hit| {
                let mut fields = tag_match(&hit, authored_tags);
                let filename = display_native_name(hit.relative.file_name().unwrap_or_default());
                let header =
                    folded_search_text(&hit.relative, &filename, &hit.title, &hit.detail, "");
                let mut rows = explain.query(params![hit.document_id, hit.version.as_slice()])?;
                if let Some(row) = rows.next()? {
                    let source_title: bool = row.get(1)?;
                    let folded = row.get_ref(0)?.as_str()?;
                    let has_term = |value: &str| terms.iter().any(|term| value.contains(term));
                    if rank == ResearchRank::ExactTitle
                        || ((source_title || hit.title != filename)
                            && has_term(&hit.title.to_lowercase()))
                    {
                        fields.insert(MatchField::Title);
                    }
                    if rank == ResearchRank::ExactFilename || has_term(&filename.to_lowercase()) {
                        fields.insert(MatchField::Filename);
                    }
                    if has_term(&hit.relative.to_string_lossy().to_lowercase()) {
                        fields.insert(MatchField::Path);
                    }
                    if has_term(&hit.detail.to_lowercase()) {
                        fields.insert(MatchField::Detail);
                    }
                    if folded.strip_prefix(&header).is_some_and(has_term) {
                        fields.insert(MatchField::Body);
                    }
                }
                Ok(RankedResearchHit { hit, fields })
            })
            .collect()
    }
}

fn tag_match(hit: &Hit, authored_tags: bool) -> MatchFields {
    let mut fields = MatchFields::default();
    if authored_tags && hit.is_markdown() {
        fields.insert(MatchField::Tag);
    }
    fields
}
