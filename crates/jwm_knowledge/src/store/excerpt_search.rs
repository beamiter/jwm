//! Bounded literal search over saved evidence, independent of source availability.

use super::{Result, SearchMetadataFilter, SpaceId, Store, StoreError, absolute_path, decode_path};
use jwm_file_core::Cancellation;
use rusqlite::{Row, Statement, params};
use serde::Deserialize;
use std::{borrow::Cow, io, path::PathBuf};

const MAX_RESULTS: usize = 120;
const MAX_QUERY_BYTES: usize = 1024;
const MAX_SCAN_ROWS: usize = 2048;
const MAX_SCAN_BYTES: i64 = 8 * 1024 * 1024;
// Permit one larger record per scan when needed. A valid 8 MiB text selection
// can take up to 48 MiB as escaped JSON.
const MAX_RECORD_BYTES: i64 = 50 * 1024 * 1024;
const PREVIEW_CHARS: usize = 200;
const PREVIEW_BEFORE_MATCH: usize = 32;

pub(super) const SCHEMA_V9: &str = "CREATE INDEX excerpts_space_search ON excerpts(space_id, id);";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExcerptSearchKind {
    Text,
    Pdf,
    Image,
    Media,
}

impl ExcerptSearchKind {
    fn from_sql(kind: &str) -> Result<Self> {
        match kind {
            "text" => Ok(Self::Text),
            "pdf-page" => Ok(Self::Pdf),
            "image-region" => Ok(Self::Image),
            "media-time" => Ok(Self::Media),
            _ => Err(StoreError::Invalid("Invalid saved anchor kind")),
        }
    }

    fn has_quote(self) -> bool {
        matches!(self, Self::Text | Self::Pdf)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExcerptSearchHit {
    pub excerpt_id: String,
    pub document_id: String,
    pub path: PathBuf,
    pub kind: ExcerptSearchKind,
    pub quote_match: bool,
    pub comment_match: bool,
    pub preview: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExcerptSearchCursor {
    space: SpaceId,
    revision: i64,
    terms: Vec<String>,
    filter: SearchMetadataFilter,
    after: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExcerptSearchPage {
    pub hits: Vec<ExcerptSearchHit>,
    /// There can be a continuation even when the current scan has no matches.
    pub next: Option<ExcerptSearchCursor>,
    /// Oversized records ignored in this scan.
    pub skipped_oversized: usize,
    pub revision: i64,
}

impl Store {
    /// All pre-parsed literal terms must occur within one saved record, across
    /// its quote and comment. Matching uses Unicode lowercase, independent of
    /// the source filesystem. A hit identifies saved content in a currently
    /// tracked document. Reopening its original still requires live verification.
    ///
    /// Pass at most 120 results and reuse the opaque continuation with the same
    /// space, terms and facets. Tag facets here only apply to stored tags for
    /// non-Markdown documents. Authored Markdown tags require the live source.
    pub fn search_excerpts(
        &self,
        space: SpaceId,
        terms: &[String],
        filter: &SearchMetadataFilter,
        after: Option<&ExcerptSearchCursor>,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<ExcerptSearchPage> {
        check(cancel)?;
        if !(1..=MAX_RESULTS).contains(&limit) {
            return Err(StoreError::Invalid("Invalid saved excerpt result limit"));
        }
        let terms = search_terms(terms)?;
        let snapshot = self.0.unchecked_transaction()?;
        let revision = self.search_metadata_revision(space)?;
        if after.is_some_and(|cursor| {
            cursor.space != space
                || cursor.revision != revision
                || cursor.terms != terms
                || &cursor.filter != filter
        }) {
            return Err(StoreError::SearchExpired);
        }
        let mut page = ExcerptSearchPage {
            hits: Vec::new(),
            next: None,
            skipped_oversized: 0,
            revision,
        };
        if terms.is_empty() {
            snapshot.commit()?;
            return Ok(page);
        }

        let mut facet = (filter != &SearchMetadataFilter::default())
            .then(|| self.search_metadata_predicate(space, filter))
            .transpose()?;
        let mut candidate_query = snapshot.prepare(
            "SELECT e.id, sd.document_id, d.current_path, e.anchor_kind,
                    octet_length(e.anchor_json), octet_length(e.comment)
             FROM excerpts e INDEXED BY excerpts_space_search
             JOIN versions v ON v.id=e.version_id
             JOIN documents d ON d.id=v.document_id
             LEFT JOIN space_documents sd ON sd.space_id=e.space_id AND sd.document_id=d.id
             WHERE e.space_id=? AND e.id>? ORDER BY e.id LIMIT ?",
        )?;
        let mut content = snapshot.prepare(
            "SELECT CASE WHEN ? THEN anchor_json ELSE '' END, comment
             FROM excerpts WHERE id=? AND space_id=?",
        )?;
        let mut last_id = after.map_or_else(String::new, |cursor| cursor.after.clone());
        let mut candidates =
            candidate_query.query(params![space.0, last_id, MAX_SCAN_ROWS as i64 + 1])?;
        let mut scanned_bytes = 0;
        let mut has_more = false;
        for count in 0.. {
            check(cancel)?;
            let Some(row) = candidates.next()? else { break };
            if count == MAX_SCAN_ROWS || page.hits.len() == limit {
                has_more = true;
                break;
            }
            let id: String = row.get(0)?;
            let Some(document) = row.get::<_, Option<String>>(1)? else {
                last_id = id;
                continue;
            };
            let path = decode_path(row.get(2)?);
            absolute_path(&path)?;
            if let Some(predicate) = &mut facet
                && predicate
                    .matches_path(&path)?
                    .is_none_or(|binding| binding.document_id != document)
            {
                last_id = id;
                continue;
            }
            let kind = ExcerptSearchKind::from_sql(text_column(row, 3)?)?;
            let anchor_bytes: i64 = row.get(4)?;
            let comment_bytes: i64 = row.get(5)?;
            let bytes =
                comment_bytes.saturating_add(if kind.has_quote() { anchor_bytes } else { 0 });
            if bytes > MAX_RECORD_BYTES {
                page.skipped_oversized += 1;
            } else {
                if scanned_bytes != 0 && scanned_bytes + bytes > MAX_SCAN_BYTES {
                    has_more = true;
                    break;
                }
                scanned_bytes += bytes;
                if let Some(found) = search_record(&mut content, space, &id, kind, &terms, cancel)?
                {
                    page.hits.push(ExcerptSearchHit {
                        excerpt_id: id.clone(),
                        document_id: document,
                        path,
                        kind,
                        quote_match: found.quote,
                        comment_match: found.comment,
                        preview: found.preview,
                    });
                }
            }
            last_id = id;
        }
        if has_more {
            page.next = Some(ExcerptSearchCursor {
                space,
                revision,
                terms,
                filter: filter.clone(),
                after: last_id,
            });
        }
        check(cancel)?;
        // The statements hold the single read snapshot throughout the scan.
        // A later continuation compares the current durable revision again.
        drop(candidates);
        drop(candidate_query);
        drop(content);
        drop(facet);
        snapshot.commit()?;
        Ok(page)
    }
}

fn check(cancel: &Cancellation) -> Result<()> {
    cancel.check().map_err(|_| {
        io::Error::new(io::ErrorKind::Interrupted, "Saved excerpt search cancelled")
    })?;
    Ok(())
}

fn search_terms(terms: &[String]) -> Result<Vec<String>> {
    if terms.len() > MAX_QUERY_BYTES
        || terms
            .iter()
            .try_fold(0usize, |length, term| {
                length
                    .checked_add(term.len())
                    .filter(|sum| *sum <= MAX_QUERY_BYTES)
            })
            .is_none()
        || terms.iter().any(|term| term.trim().is_empty())
    {
        return Err(StoreError::Invalid("Invalid saved excerpt query"));
    }
    Ok(terms.iter().map(|term| term.to_lowercase()).collect())
}

fn text_column<'row>(row: &'row Row<'_>, index: usize) -> Result<&'row str> {
    row.get_ref(index)?
        .as_str()
        .map_err(|_| StoreError::Invalid("Invalid saved excerpt text"))
}

#[derive(Deserialize)]
struct Quote<'a> {
    #[serde(borrow)]
    quote: Cow<'a, str>,
}

#[derive(Deserialize)]
struct PdfQuote<'a> {
    #[serde(borrow)]
    selector: Quote<'a>,
}

struct Match {
    quote: bool,
    comment: bool,
    preview: String,
}

fn search_record(
    content: &mut Statement<'_>,
    space: SpaceId,
    id: &str,
    kind: ExcerptSearchKind,
    terms: &[String],
    cancel: &Cancellation,
) -> Result<Option<Match>> {
    let mut rows = content.query(params![kind.has_quote(), id, space.0])?;
    let Some(row) = rows.next()? else {
        return Err(StoreError::Invalid(
            "Saved excerpt disappeared from its search snapshot",
        ));
    };
    let quote: Cow<'_, str> = match kind {
        ExcerptSearchKind::Text => serde_json::from_str::<Quote<'_>>(text_column(row, 0)?)?.quote,
        ExcerptSearchKind::Pdf => {
            serde_json::from_str::<PdfQuote<'_>>(text_column(row, 0)?)?
                .selector
                .quote
        }
        ExcerptSearchKind::Image | ExcerptSearchKind::Media => Cow::Borrowed(""),
    };
    let comment = text_column(row, 1)?;
    let (folded_quote, folded_comment) = (quote.to_lowercase(), comment.to_lowercase());
    let mut quote_at = None;
    let mut comment_at = None;
    for term in terms {
        check(cancel)?;
        let q = folded_quote.find(term);
        let c = folded_comment.find(term);
        if q.is_none() && c.is_none() {
            return Ok(None);
        }
        quote_at = quote_at.or(q);
        comment_at = comment_at.or(c);
    }
    let preview = match (quote_at, comment_at) {
        (Some(at), _) => preview(&quote, at),
        (_, Some(at)) => preview(comment, at),
        (None, None) => return Ok(None),
    };
    Ok(Some(Match {
        quote: quote_at.is_some(),
        comment: comment_at.is_some(),
        preview,
    }))
}

pub(crate) fn preview(text: &str, folded_offset: usize) -> String {
    let offset = if text.is_ascii() {
        folded_offset
    } else {
        let mut folded_bytes = 0;
        text.char_indices()
            .find_map(|(offset, character)| {
                folded_bytes += character.to_lowercase().map(char::len_utf8).sum::<usize>();
                (folded_bytes > folded_offset).then_some(offset)
            })
            .unwrap_or(0)
    };
    let start = text[..offset]
        .char_indices()
        .rev()
        .nth(PREVIEW_BEFORE_MATCH - 1)
        .map_or(0, |(position, _)| position);
    let end = text[start..]
        .char_indices()
        .nth(PREVIEW_CHARS)
        .map_or(text.len(), |(position, _)| start + position);
    let before = if start > 0 { "…" } else { "" };
    let after = if end < text.len() { "…" } else { "" };
    let visible = text[start..end].replace('\0', "�");
    format!("{before}{visible}{after}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        anchors::TextAnchor,
        code_anchors::{CodeAnchor, CodeLineRange},
        pdf_anchors::{PdfAnchor, PdfPageSize, PdfPageText, PdfRect, PdfWordBox},
        store::{Excerpt, FileObservation, PdfExcerpt, ReadingState, VersionId},
    };
    use rusqlite::Connection;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

    const SOURCE_ID: &[u8] = b"recorded source identity";
    const ROOT: &str = "/jwm-excerpt-search-offline";

    fn store() -> (Store, SpaceId) {
        let store = Store::initialize(Connection::open_in_memory().unwrap()).unwrap();
        let space = store.create_space("Contact research").unwrap();
        (store, space)
    }

    fn register(store: &mut Store, space: SpaceId, relative: &Path) -> (String, VersionId) {
        store.allow_root(space, Path::new(ROOT), b"root").unwrap();
        store
            .register_file(
                space,
                FileObservation {
                    root_path: Path::new(ROOT),
                    root_identity: b"root",
                    relative_path: relative,
                    source_identity: SOURCE_ID,
                    version_fingerprint: b"version",
                    notes_id: None,
                },
            )
            .unwrap()
    }

    fn id(serial: usize) -> String {
        format!("{serial:032x}")
    }

    fn save(
        store: &mut Store,
        space: SpaceId,
        version: VersionId,
        serial: usize,
        quote: &str,
        comment: &str,
    ) {
        store
            .capture(
                space,
                &Excerpt {
                    id: id(serial),
                    version,
                    anchor: TextAnchor::capture(quote, 0..quote.len()).unwrap(),
                    comment: comment.to_owned(),
                },
            )
            .unwrap();
    }

    fn search(store: &Store, space: SpaceId, terms: &[&str]) -> ExcerptSearchPage {
        store
            .search_excerpts(
                space,
                &terms
                    .iter()
                    .map(|term| (*term).to_owned())
                    .collect::<Vec<_>>(),
                &SearchMetadataFilter::default(),
                None,
                10,
                &Cancellation::default(),
            )
            .unwrap()
    }

    #[test]
    fn unicode_phrases_and_technical_punctuation_match_original_saved_fields() {
        let (mut store, space) = store();
        let (_, version) = register(&mut store, space, Path::new("contact.rs"));
        let source = "let état = \"接触%_.*\";\n";
        let anchor = TextAnchor::capture_code(
            source,
            CodeAnchor::new(CodeLineRange::new(1, 1).unwrap(), None),
        )
        .unwrap();
        store
            .capture_code(
                space,
                &Excerpt {
                    id: id(1),
                    version,
                    anchor,
                    comment: "Retarget gait".into(),
                },
                store.root_authorization(space).unwrap().0,
            )
            .unwrap();

        let (_, version) = register(&mut store, space, Path::new("contact.pdf"));
        let text = format!("{}\\\"接触\"\n平衡", "İ".repeat(240));
        let size = PdfPageSize::from_points(100., 100.).unwrap();
        let words = [PdfWordBox {
            range: 0..text.len(),
            bounds: PdfRect::from_points(1., 1., 90., 10.).unwrap(),
        }];
        let page = PdfPageText::new(1, None, size, &text, &words).unwrap();
        store
            .capture_pdf(
                space,
                &PdfExcerpt {
                    id: id(2),
                    version,
                    anchor: PdfAnchor::capture(&page, 0..text.len()).unwrap(),
                    comment: "Author's note %_.".into(),
                },
            )
            .unwrap();

        let result = search(&store, space, &["ÉTAT", "接触%_.*", "RETARGET GAIT"]);
        let [code] = result.hits.as_slice() else {
            panic!("{result:?}")
        };
        assert_eq!(code.excerpt_id, id(1));
        assert_eq!(code.kind, ExcerptSearchKind::Text);
        assert!(code.quote_match && code.comment_match);
        assert_eq!(code.preview, source);
        assert!(search(&store, space, &["接触%_x"]).hits.is_empty());
        assert!(
            search(&store, space, &["retarget", "author's"])
                .hits
                .is_empty()
        );

        let result = search(&store, space, &["接触\"\n平衡"]);
        let [pdf] = result.hits.as_slice() else {
            panic!("{result:?}")
        };
        assert_eq!(pdf.kind, ExcerptSearchKind::Pdf);
        assert!(pdf.quote_match && !pdf.comment_match);
        assert!(pdf.preview.starts_with('…'));
        assert!(pdf.preview.ends_with("接触\"\n平衡"));
        assert!(pdf.preview.chars().count() <= PREVIEW_CHARS + 2);

        let result = search(&store, space, &["AUTHOR'S NOTE %_."]);
        let [pdf] = result.hits.as_slice() else {
            panic!("{result:?}")
        };
        assert!(!pdf.quote_match && pdf.comment_match);
        assert_eq!(pdf.preview, "Author's note %_.");
        assert_eq!(search(&store, space, &["触"]).hits.len(), 2);
    }

    #[cfg(all(feature = "image-reader", feature = "media-reader"))]
    #[test]
    fn image_and_media_comments_are_literal_fields_without_a_text_quote() {
        use crate::{
            image_anchors::{ImageAnchor, ImageFrame, ImageSelection},
            media_anchors::{MediaAnchor, MediaSelection, MediaTimeline, MediaTracks},
            store::{ImageExcerpt, MediaExcerpt},
        };
        let (mut store, space) = store();
        let (_, version) = register(&mut store, space, Path::new("contact.png"));
        let frame = ImageFrame::new(100, 100).unwrap();
        store
            .capture_image(
                space,
                &ImageExcerpt {
                    id: id(1),
                    version,
                    anchor: ImageAnchor::capture(frame, ImageSelection::Whole).unwrap(),
                    comment: "接触\0图像".into(),
                },
            )
            .unwrap();
        let (_, version) = register(&mut store, space, Path::new("contact.wav"));
        let timeline = MediaTimeline::new(1_000_000_000, 1, 0).unwrap();
        let anchor = MediaAnchor::capture(
            timeline,
            MediaSelection::Point { at_ns: 0 },
            MediaTracks::default(),
        )
        .unwrap();
        store
            .capture_media(
                space,
                &MediaExcerpt {
                    id: id(2),
                    version,
                    anchor,
                    comment: "接触音频".into(),
                },
            )
            .unwrap();
        let result = search(&store, space, &["接触"]);
        let [image, media] = result.hits.as_slice() else {
            panic!("{result:?}")
        };
        assert_eq!(image.kind, ExcerptSearchKind::Image);
        assert_eq!(image.preview, "接触�图像");
        assert_eq!(media.kind, ExcerptSearchKind::Media);
        assert_eq!(media.preview, "接触音频");
        assert!(
            result
                .hits
                .iter()
                .all(|hit| hit.comment_match && !hit.quote_match)
        );
        assert!(search(&store, space, &["duration_ns"]).hits.is_empty());
    }

    #[test]
    fn empty_scan_continues_and_cursors_bind_to_revision_space_terms_and_facets() {
        let (mut store, space) = store();
        let other = store.create_space("Other project").unwrap();
        let (_, version) = register(&mut store, space, Path::new("paper.txt"));
        save(&mut store, space, version, 0, "Other saved material", "");
        store
            .0
            .execute(
                "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i+1<?)
             INSERT INTO excerpts(id, space_id, version_id, anchor_json, comment)
             SELECT printf('%032x',i), e.space_id, e.version_id, e.anchor_json, e.comment
             FROM seq CROSS JOIN excerpts e WHERE e.id=?",
                params![MAX_SCAN_ROWS as i64, id(0)],
            )
            .unwrap();
        save(
            &mut store,
            space,
            version,
            MAX_SCAN_ROWS,
            "后续页面",
            "Target",
        );
        let query = ["目标".to_owned(), "target".to_owned()];
        let result = search(&store, space, &["target"]);
        assert!(result.hits.is_empty());
        let cursor = result.next.as_ref().unwrap();
        let filter = SearchMetadataFilter::default();
        let cancel = Cancellation::default();
        let next = store
            .search_excerpts(space, &["target".into()], &filter, Some(cursor), 1, &cancel)
            .unwrap();
        assert_eq!(next.hits[0].excerpt_id, id(MAX_SCAN_ROWS));
        assert!(next.next.is_none());
        assert_eq!(result.revision, next.revision);

        assert!(matches!(
            store.search_excerpts(space, &query, &filter, Some(cursor), 1, &cancel),
            Err(StoreError::SearchExpired)
        ));
        assert!(matches!(
            store.search_excerpts(other, &["target".into()], &filter, Some(cursor), 1, &cancel),
            Err(StoreError::SearchExpired)
        ));
        let collection = SearchMetadataFilter {
            collection: Some("Other".into()),
            ..filter.clone()
        };
        assert!(matches!(
            store.search_excerpts(
                space,
                &["target".into()],
                &collection,
                Some(cursor),
                1,
                &cancel
            ),
            Err(StoreError::SearchExpired)
        ));
        save(
            &mut store,
            space,
            version,
            MAX_SCAN_ROWS + 1,
            "Another target",
            "",
        );
        assert!(matches!(
            store.search_excerpts(space, &["target".into()], &filter, Some(cursor), 1, &cancel),
            Err(StoreError::SearchExpired)
        ));
        cancel.cancel();
        assert!(
            matches!(store.search_excerpts(space, &["target".into()], &filter, None, 1, &cancel),
            Err(StoreError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
    }

    #[test]
    fn offline_results_obey_space_membership_current_raw_path_and_facets() {
        let (mut store, space) = store();
        let other = store.create_space("Other project").unwrap();
        let relative = Path::new(OsStr::from_bytes(b"old\xff.txt"));
        let (document, version) = register(&mut store, space, relative);
        let (shared_document, shared_version) = register(&mut store, other, relative);
        assert_eq!(
            (document.clone(), version),
            (shared_document, shared_version)
        );
        save(
            &mut store,
            space,
            version,
            1,
            "Verified offline evidence",
            "",
        );
        save(
            &mut store,
            other,
            version,
            2,
            "Other space offline evidence",
            "",
        );
        let renamed = Path::new(ROOT).join(OsStr::from_bytes(b"renamed\xff.txt"));
        store
            .0
            .execute(
                "UPDATE documents SET current_path=? WHERE id=?",
                params![renamed.as_os_str().as_bytes(), document],
            )
            .unwrap();
        let collection = store.create_collection(space, "接触约束").unwrap();
        store
            .set_membership(space, collection, &document, true)
            .unwrap();
        store
            .set_reading_state(space, &document, ReadingState::Organized)
            .unwrap();
        store
            .set_document_tags(space, &document, &renamed, SOURCE_ID, &["Retarget".into()])
            .unwrap();
        assert!(!renamed.exists());
        store.revoke_root(space, Path::new(ROOT)).unwrap();
        let filter = SearchMetadataFilter {
            collection: Some("接触约束".into()),
            reading_state: Some(ReadingState::Organized),
            has_annotation: true,
            tags: vec!["RETARGET".into()],
        };
        let result = store
            .search_excerpts(
                space,
                &["offline".into()],
                &filter,
                None,
                10,
                &Cancellation::default(),
            )
            .unwrap();
        let [hit] = result.hits.as_slice() else {
            panic!("{result:?}")
        };
        assert_eq!(hit.excerpt_id, id(1));
        assert_eq!(hit.path, renamed);
        assert_eq!(hit.document_id, document);
        assert_eq!(
            search(&store, other, &["offline"]).hits[0].excerpt_id,
            id(2)
        );
        store.remove_document(space, &document).unwrap();
        assert!(search(&store, space, &["offline"]).hits.is_empty());
        assert_eq!(search(&store, other, &["offline"]).hits.len(), 1);
    }

    #[test]
    fn byte_budget_continues_and_v8_migration_preserves_searchable_records() {
        let (mut store, space) = store();
        let (_, version) = register(&mut store, space, Path::new("paper.txt"));
        let comment = format!("{}target", "x".repeat(MAX_SCAN_BYTES as usize / 2));
        save(&mut store, space, version, 1, "First original", &comment);
        save(&mut store, space, version, 2, "Second original", &comment);
        store
            .0
            .execute_batch("DROP INDEX excerpts_space_search; PRAGMA user_version=8;")
            .unwrap();
        let store = Store::initialize(store.0).unwrap();
        let result = search(&store, space, &["target"]);
        let [first] = result.hits.as_slice() else {
            panic!("{result:?}")
        };
        assert_eq!(first.excerpt_id, id(1));
        assert!(first.preview.ends_with("target"));
        let next = store
            .search_excerpts(
                space,
                &["target".into()],
                &SearchMetadataFilter::default(),
                result.next.as_ref(),
                10,
                &Cancellation::default(),
            )
            .unwrap();
        assert_eq!(next.hits[0].excerpt_id, id(2));
        assert!(next.next.is_none());
        assert_eq!(
            store
                .locate_excerpt(&id(1))
                .unwrap()
                .unwrap()
                .excerpt
                .quote(),
            "First original"
        );
    }
}
