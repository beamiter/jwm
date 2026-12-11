//! Indexed name candidates and match-field explanations for research search.

use super::{
    HIT_COLUMNS, Hit, Kind, PhraseFilter, QuestionRanking, QuestionStatistics,
    REFERENCE_EXTRACTOR_REVISION, RELEVANCE_EXTRACTOR_REVISION, Result, SEARCH_QUERY_MAX_BYTES,
    SEARCH_RESULT_LIMIT, Scope, SearchMode, Store, TagFilter, append_tag_checks,
    folded_search_text, hit, normalized_tags, question_english::EnglishMatcher, question_scoring,
    research_terms,
};
use jwm_file_core::{Cancellation, display_native_name};
use rusqlite::{params, params_from_iter, types::Value};
use std::{cmp::Ordering, os::unix::ffi::OsStrExt, path::Path};

pub struct QuestionAfter<'a> {
    pub score: f64,
    /// Order of this root against the root that produced the last result.
    pub root_order: Ordering,
    pub relative: &'a Path,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuestionTokenizer {
    Trigram,
    HanBigram,
    EnglishPorter,
}

impl QuestionTokenizer {
    fn table(self) -> &'static str {
        match self {
            Self::Trigram => "content_terms",
            Self::HanBigram => "question_cjk",
            Self::EnglishPorter => "question_en",
        }
    }
}

pub struct QuestionRequest<'a> {
    pub terms: &'a [String],
    pub tokenizer: QuestionTokenizer,
    pub kind: Option<Kind>,
    pub tags: &'a [String],
    pub include_non_markdown: bool,
    pub ranking: Option<&'a QuestionRanking>,
    pub required_phrases: &'a [String],
    pub after: Option<QuestionAfter<'a>>,
    pub limit: usize,
    pub cancel: &'a Cancellation,
}

pub struct ScoredResearchHit {
    pub ranked: RankedResearchHit,
    /// FTS5 BM25 uses smaller scores for more relevant documents.
    pub score: f64,
}

pub struct QuestionPage {
    pub hits: Vec<ScoredResearchHit>,
    pub has_more: bool,
}

/// Search ranks are disjoint and ordered strongest first. Within each rank,
/// hits are ordered by the raw relative path.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(i64)]
pub enum ResearchRank {
    ExactTitle = 1,
    ExactFilename = 2,
    ExactTag = 3,
    ExactPhrase = 4,
    Lexical = 5,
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

/// Exact tag ranking applies to one complete free-text term.
pub fn literal_search_tag(query: &str) -> Option<String> {
    let terms = research_terms(query);
    let [term] = terms.as_slice() else {
        return None;
    };
    let key = term.trim();
    jwm_markdown::metadata::valid_tag(key).then(|| key.to_owned())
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

pub(super) fn append_exact_tag_exclusion(
    sql: &mut String,
    args: &mut Vec<Value>,
    tag: Option<&str>,
) {
    if let Some(tag) = tag {
        sql.push_str(
            " AND NOT EXISTS (SELECT 1 FROM research_tags t JOIN research_reference_sets rs
                               ON rs.document_id=t.document_id AND rs.file_version=d.version
                               AND rs.extractor_version=?
                               WHERE t.document_id=d.id AND t.tag=?)",
        );
        args.push(Value::Integer(REFERENCE_EXTRACTOR_REVISION));
        args.push(Value::Text(tag.into()));
    }
}

pub(super) fn append_phrase_filter(
    sql: &mut String,
    args: &mut Vec<Value>,
    filter: Option<PhraseFilter<'_>>,
) {
    let phrase = match filter {
        Some(PhraseFilter::Only(phrase)) => {
            sql.push_str(" AND instr(d.folded,?) > 0");
            phrase
        }
        Some(PhraseFilter::Exclude(phrase)) => {
            sql.push_str(" AND instr(d.folded,?) = 0");
            phrase
        }
        None => return,
    };
    args.push(Value::Text(phrase.into()));
}

fn question_expression(
    terms: &[String],
    tokenizer: QuestionTokenizer,
) -> Result<(Vec<String>, String)> {
    let minimum = if tokenizer == QuestionTokenizer::Trigram {
        3
    } else {
        1
    };
    if terms.is_empty()
        || terms.len() > SEARCH_QUERY_MAX_BYTES
        || terms.iter().map(String::len).sum::<usize>() > 3 * SEARCH_QUERY_MAX_BYTES
        || terms
            .iter()
            .any(|term| term.chars().count() < minimum || term.contains('\0'))
    {
        return Err("Invalid research question terms".into());
    }
    let terms: Vec<_> = terms.iter().map(|term| term.to_lowercase()).collect();
    let expression = terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");
    Ok((terms, expression))
}

impl Store {
    /// Read statistics from a catalog containing one published source root.
    /// Separate catalogs must be supplied for aggregation across source roots.
    pub fn question_statistics(
        &self,
        scope: &Scope,
        terms: &[String],
        tokenizer: QuestionTokenizer,
        cancel: &Cancellation,
    ) -> Result<Option<QuestionStatistics>> {
        cancel.check()?;
        if !self.scope_current(scope)?
            || (tokenizer == QuestionTokenizer::HanBigram && !self.relevance_current(scope)?)
            || (tokenizer == QuestionTokenizer::EnglishPorter
                && !self.english_question_available()?)
        {
            return Ok(None);
        }
        let published: i64 =
            self.0
                .query_row("SELECT count(*) FROM roots WHERE generation>0", [], |row| {
                    row.get(0)
                })?;
        if published != 1 {
            return Err("Question statistics require one published root per catalog".into());
        }
        let (_, expression) = question_expression(terms, tokenizer)?;
        let stats = question_scoring::statistics(
            &self.0,
            tokenizer.table(),
            &expression,
            terms.len(),
            cancel,
        )?;
        cancel.check()?;
        Ok(self.scope_current(scope)?.then_some(stats))
    }

    /// Rank a natural-language question over the exact published generation.
    /// All query terms are optional scoring signals, with pending files excluded.
    pub fn search_research_question_page(
        &self,
        scope: &Scope,
        request: QuestionRequest<'_>,
    ) -> Result<Option<QuestionPage>> {
        self.search_scored_research_page(scope, request, false)
    }

    /// Rank one plain literal term with the existing trigram index. Exact
    /// source names and authored tags remain in their preceding ranks.
    pub fn search_research_literal_page(
        &self,
        scope: &Scope,
        request: QuestionRequest<'_>,
    ) -> Result<Option<QuestionPage>> {
        request.cancel.check()?;
        let [term] = request.terms else {
            return Err("Literal ranking requires one plain term".into());
        };
        if request.tokenizer != QuestionTokenizer::Trigram
            || term.chars().count() < 3
            || term.len() > SEARCH_QUERY_MAX_BYTES
            || !term.chars().all(char::is_alphanumeric)
            || !request.required_phrases.is_empty()
        {
            return Err("Literal ranking requires one plain trigram term".into());
        }
        self.search_scored_research_page(scope, request, true)
    }

    fn search_scored_research_page(
        &self,
        scope: &Scope,
        request: QuestionRequest<'_>,
        literal: bool,
    ) -> Result<Option<QuestionPage>> {
        let _guard = question_scoring::QueryGuard::new(&self.0, request.cancel)?;
        if !(1..=SEARCH_RESULT_LIMIT).contains(&request.limit)
            || request.required_phrases.len() > SEARCH_QUERY_MAX_BYTES
            || request
                .required_phrases
                .iter()
                .map(String::len)
                .sum::<usize>()
                > SEARCH_QUERY_MAX_BYTES * 3
            || request
                .required_phrases
                .iter()
                .any(|phrase| phrase.is_empty())
            || request
                .after
                .as_ref()
                .is_some_and(|after| !after.score.is_finite())
        {
            return Err("Invalid research question request".into());
        }
        if !self.scope_current(scope)?
            || (request.tokenizer == QuestionTokenizer::HanBigram
                && !self.relevance_current(scope)?)
            || (request.tokenizer == QuestionTokenizer::EnglishPorter
                && !self.english_question_available()?)
        {
            return Ok(None);
        }
        let filter = TagFilter {
            tags: request.tags,
            include_non_markdown: request.include_non_markdown,
        };
        let tags = normalized_tags(request.kind, filter)?;
        if !tags.is_empty() && !self.authored_metadata_current(scope)? {
            return Ok(None);
        }
        let (terms, expression) = question_expression(request.terms, request.tokenizer)?;
        let name = literal.then(|| terms[0].as_str());
        let exclude_name = if let Some(name) = name
            && self.relevance_current(scope)?
            && self.has_exact_names(scope, name)?
        {
            Some(name)
        } else {
            None
        };
        let exact_tag = name
            .filter(|_| request.kind.is_none_or(|kind| kind == Kind::Note))
            .and_then(literal_search_tag);
        let exact_tag = if let Some(tag) = exact_tag
            && self.authored_metadata_current(scope)?
            && self.has_authored_tag(scope, &tag)?
        {
            Some(tag)
        } else {
            None
        };
        let table = request.tokenizer.table();
        let mut args = Vec::new();
        let score = if let Some(ranking) = request.ranking {
            args.push(Value::Blob(ranking.bytes().to_vec()));
            format!("jwm_question_rank({table}, ?1)")
        } else {
            format!("bm25({table})")
        };
        let mut sql = format!(
            "SELECT {HIT_COLUMNS},{score} FROM {table}
             CROSS JOIN docs d ON d.id={table}.rowid
             JOIN roots r ON r.id=d.root_id LEFT JOIN research_pdf p ON p.document_id=d.id
             WHERE {table} MATCH ? AND d.root_id=? AND r.incarnation=? AND r.generation=?
               AND d.kind IN (?,?,?,?)
               AND NOT EXISTS (SELECT 1 FROM research_work w
                               WHERE w.root_id=d.root_id AND w.relative=d.relative)"
        );
        args.extend([
            Value::Text(expression),
            Value::Integer(scope.id),
            Value::Blob(scope.incarnation.to_vec()),
            Value::Integer(scope.generation),
        ]);
        args.extend(Kind::RESEARCH.map(Value::Integer));
        if let Some(kind) = request.kind {
            sql.push_str(" AND d.kind=?");
            args.push(Value::Integer(kind as i64));
        }
        for phrase in request.required_phrases {
            sql.push_str(" AND instr(d.folded,?)>0");
            args.push(Value::Text(phrase.to_lowercase()));
        }
        append_tag_checks(
            &mut sql,
            &mut args,
            TagFilter {
                tags: &tags,
                ..filter
            },
            false,
        );
        append_name_exclusion(&mut sql, &mut args, exclude_name);
        append_exact_tag_exclusion(&mut sql, &mut args, exact_tag.as_deref());
        if let Some(after) = &request.after {
            match after.root_order {
                Ordering::Less => {
                    sql.push_str(&format!(" AND {score}>?"));
                    args.push(Value::Real(after.score));
                }
                Ordering::Greater => {
                    sql.push_str(&format!(" AND {score}>=?"));
                    args.push(Value::Real(after.score));
                }
                Ordering::Equal => {
                    sql.push_str(&format!(" AND ({score}>? OR ({score}=? AND d.relative>?))"));
                    args.extend([
                        Value::Real(after.score),
                        Value::Real(after.score),
                        Value::Blob(after.relative.as_os_str().as_bytes().to_vec()),
                    ]);
                }
            }
        }
        sql.push_str(&format!(" ORDER BY {score},d.relative LIMIT ?"));
        args.push(Value::Integer((request.limit + 1) as i64));
        let mut scored = self
            .0
            .prepare(&sql)?
            .query_map(params_from_iter(args), |row| {
                Ok((hit(row)?, row.get::<_, f64>(17)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = scored.len() > request.limit;
        scored.truncate(request.limit);
        let scores = scored.iter().map(|(_, score)| *score).collect::<Vec<_>>();
        let hits = self.explain_matches(
            scored.into_iter().map(|(hit, _)| hit).collect(),
            &terms,
            ResearchRank::Lexical,
            !tags.is_empty(),
            None,
            Some((request.tokenizer, request.cancel)),
        )?;
        request.cancel.check()?;
        Ok(self.scope_current(scope)?.then_some(QuestionPage {
            hits: hits
                .into_iter()
                .zip(scores)
                .map(|(ranked, score)| ScoredResearchHit { ranked, score })
                .collect(),
            has_more,
        }))
    }

    /// A live scope reports whether exact-name ranks have been rebuilt.
    /// Lexical search remains available on older indexed scopes.
    pub fn research_relevance_current(&self, scope: &Scope) -> Result<Option<bool>> {
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        let current = self.relevance_current(scope)?;
        Ok(self.scope_current(scope)?.then_some(current))
    }

    /// Check whether the published exact-name index could contribute a rank.
    /// The second flag is a superset of eligible title or filename matches;
    /// callers still apply scoped result filters when reading those ranks.
    pub fn research_name_presence(
        &self,
        scope: &Scope,
        query: &str,
    ) -> Result<Option<(bool, bool)>> {
        if query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err("Content query is longer than 256 bytes".into());
        }
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        let ready = self.relevance_current(scope)?;
        let present = if ready {
            let key = normalized(&research_terms(query).join(" "));
            !key.is_empty() && self.has_exact_names(scope, &key)?
        } else {
            false
        };
        Ok(self.scope_current(scope)?.then_some((ready, present)))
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
        let phrase = (terms.len() > 1 && exact_available).then(|| terms.join(" "));
        let exact_tag = literal_search_tag(request.query)
            .filter(|_| request.kind.is_none_or(|kind| kind == Kind::Note));
        let exact_tag = if let Some(tag) = exact_tag.as_deref()
            && self.authored_metadata_current(scope)?
            && self.has_authored_tag(scope, tag)?
        {
            Some(tag)
        } else {
            None
        };
        let after = request
            .after_relative
            .map(|relative| (scope.root.path.as_path(), relative));
        let exclude_exact_key = if exact_available && self.has_exact_names(scope, &key)? {
            Some(key.as_str())
        } else {
            None
        };
        let (hits, has_more) = match (request.rank, exact_tag) {
            (ResearchRank::Lexical, _) => self.search_hits(
                request.query,
                request.kind,
                Some(std::slice::from_ref(scope)),
                after,
                request.limit,
                SearchMode::Research {
                    filter,
                    exclude_exact_key,
                    exclude_exact_tag: exact_tag,
                    phrase: phrase.as_deref().map(PhraseFilter::Exclude),
                },
            )?,
            (ResearchRank::ExactPhrase, _) if phrase.is_some() => self.search_hits(
                request.query,
                request.kind,
                Some(std::slice::from_ref(scope)),
                after,
                request.limit,
                SearchMode::Research {
                    filter,
                    exclude_exact_key,
                    exclude_exact_tag: exact_tag,
                    phrase: phrase.as_deref().map(PhraseFilter::Only),
                },
            )?,
            (ResearchRank::ExactTag, Some(tag)) => {
                let tag_filters: Vec<_> = std::iter::once(tag.to_owned())
                    .chain(tags.iter().filter(|value| value.as_str() != tag).cloned())
                    .collect();
                self.search_hits(
                    "",
                    request.kind,
                    Some(std::slice::from_ref(scope)),
                    after,
                    request.limit,
                    SearchMode::Research {
                        filter: TagFilter {
                            tags: &tag_filters,
                            include_non_markdown: false,
                        },
                        exclude_exact_key,
                        exclude_exact_tag: None,
                        phrase: None,
                    },
                )?
            }
            (ResearchRank::ExactTitle | ResearchRank::ExactFilename, _) if exact_available => {
                self.exact_name_hits(scope, request, &key, filter)?
            }
            _ => (Vec::new(), false),
        };
        let hits = self.explain_matches(
            hits,
            &terms,
            request.rank,
            !tags.is_empty(),
            exact_tag,
            None,
        )?;
        Ok(self
            .scope_current(scope)?
            .then_some(RankedResearchPage { hits, has_more }))
    }

    /// Resolve a candidate selected by another exact tag index. Suppress the
    /// path when this generation already ranks its exact title or filename.
    pub fn research_hit_for_saved_tag(
        &self,
        scope: &Scope,
        relative: &Path,
        tag: &str,
    ) -> Result<Option<Hit>> {
        let Some(hit) = self.research_hit_at(scope, relative)? else {
            return Ok(None);
        };
        if self.relevance_current(scope)?
            && self.0.query_row(
                "SELECT EXISTS(SELECT 1 FROM research_name_keys n
                 JOIN research_key_sets ks ON ks.document_id=n.document_id
                 WHERE n.document_id=? AND n.field IN (1,2) AND n.key=? AND ks.file_version=?)",
                params![hit.document_id, tag, hit.version.as_slice()],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(None);
        }
        Ok(Some(hit))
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

    fn has_authored_tag(&self, scope: &Scope, tag: &str) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM research_tags t INDEXED BY research_tag_lookup
             CROSS JOIN docs d ON d.id=t.document_id WHERE t.tag=? AND d.root_id=?)",
            params![tag, scope.id],
            |row| row.get(0),
        )?)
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
        exact_tag: Option<&str>,
        context: Option<(QuestionTokenizer, &Cancellation)>,
    ) -> Result<Vec<RankedResearchHit>> {
        let cancel = context.map(|(_, cancel)| cancel);
        if terms.is_empty() || hits.is_empty() {
            return Ok(hits
                .into_iter()
                .map(|hit| {
                    let fields = tag_match(&hit, authored_tags);
                    RankedResearchHit { hit, fields }
                })
                .collect());
        }
        let english = context
            .filter(|(tokenizer, _)| *tokenizer == QuestionTokenizer::EnglishPorter)
            .map(|(_, cancel)| EnglishMatcher::new(&self.0, terms, cancel))
            .transpose()?;
        let mut explain = self.0.prepare(
            "SELECT d.folded,EXISTS(SELECT 1 FROM research_name_keys n
                       JOIN research_key_sets k ON k.document_id=n.document_id AND k.file_version=d.version
                       WHERE n.document_id=d.id AND n.field=1),
                    EXISTS(SELECT 1 FROM research_tags t JOIN research_reference_sets rs
                       ON rs.document_id=t.document_id AND rs.file_version=d.version
                       AND rs.extractor_version=?
                       WHERE t.document_id=d.id AND t.tag=?)
             FROM docs d WHERE d.id=? AND d.version=?",
        )?;
        hits.into_iter()
            .map(|hit| {
                if let Some(cancel) = cancel {
                    cancel.check()?;
                }
                let mut fields = tag_match(&hit, authored_tags);
                let filename = display_native_name(hit.relative.file_name().unwrap_or_default());
                let header =
                    folded_search_text(&hit.relative, &filename, &hit.title, &hit.detail, "");
                let mut rows = explain.query(params![
                    REFERENCE_EXTRACTOR_REVISION,
                    exact_tag,
                    hit.document_id,
                    hit.version.as_slice()
                ])?;
                if let Some(row) = rows.next()? {
                    let source_title: bool = row.get(1)?;
                    if rank == ResearchRank::ExactTag || row.get::<_, bool>(2)? {
                        fields.insert(MatchField::Tag);
                    }
                    let folded = row.get_ref(0)?.as_str()?;
                    let has_term = |value: &str| -> Result<bool> {
                        if let Some(matcher) = &english {
                            return matcher.contains(
                                value,
                                cancel.ok_or("English match context unavailable")?,
                            );
                        }
                        Ok(terms
                            .iter()
                            .take_while(|_| cancel.is_none_or(|cancel| cancel.check().is_ok()))
                            .any(|term| value.contains(term)))
                    };
                    if rank == ResearchRank::ExactTitle
                        || ((source_title || hit.title != filename)
                            && has_term(&hit.title.to_lowercase())?)
                    {
                        fields.insert(MatchField::Title);
                    }
                    if rank == ResearchRank::ExactFilename || has_term(&filename.to_lowercase())? {
                        fields.insert(MatchField::Filename);
                    }
                    if has_term(&hit.relative.to_string_lossy().to_lowercase())? {
                        fields.insert(MatchField::Path);
                    }
                    if has_term(&hit.detail.to_lowercase())? {
                        fields.insert(MatchField::Detail);
                    }
                    if let Some(body) = folded.strip_prefix(&header)
                        && has_term(body)?
                    {
                        fields.insert(MatchField::Body);
                    }
                }
                if let Some(cancel) = cancel {
                    cancel.check()?;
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
