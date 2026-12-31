//! Durable incremental research work. Work and its extracted payload remain
//! private until a bounded publication consumes them.

use super::{
    Cancellation, FileIdentity, FileKind, Kind, MAX_RESEARCH_BYTES, MAX_RESEARCH_CATALOG_BYTES,
    MAX_RESEARCH_DOCS, PdfCoverage, Permit, PreviewSource, REFERENCE_EXTRACTOR_REVISION,
    RELEVANCE_EXTRACTOR_REVISION, RESEARCH_WALK_OPTIONS, ResearchPayload, ResearchPayloadSize,
    Result, Root, Scope, Store, bytes, identity, limit_database, open_indexed_preview, path,
    reference_kind_sql, stamp, validate_root,
};
use jwm_file_core::{IndexChildKey, IndexChildState, observe_index_child};
use rusqlite::{Transaction, TransactionBehavior, params};
use std::{
    collections::BTreeMap,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

// Advance when the checkpoint payload changes. Root-wide extractor revisions
// independently invalidate the baseline.
const EXTRACTOR_REVISION: i64 = 6;
const MAX_PENDING: i64 = 8192;
const BATCH_FILES: i64 = 32;
const BATCH_BYTES: i64 = 8 * 1024 * 1024;
const CHECKPOINT_SLICE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResearchWork {
    Idle,
    Advanced,
    /// The caller needs a complete authorized reconciliation before continuing.
    Reconcile,
}

struct Ticket {
    relative: PathBuf,
    key: IndexChildKey,
    token: [u8; 16],
}

impl Ticket {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let relative = path(row, 0)?;
        let name = relative
            .file_name()
            .ok_or(rusqlite::Error::InvalidQuery)?
            .to_owned();
        let directory = relative
            .parent()
            .ok_or(rusqlite::Error::InvalidQuery)?
            .to_owned();
        Ok(Self {
            relative,
            key: IndexChildKey {
                directory,
                directory_identity: identity(bytes(row, 1)?),
                name,
            },
            token: bytes(row, 2)?,
        })
    }

    fn raw(&self) -> &[u8] {
        self.relative.as_os_str().as_bytes()
    }
}

#[derive(Eq, PartialEq)]
struct Evidence {
    observed_kind: i64,
    item: Option<[u8; 16]>,
    version: Option<[u8; 56]>,
}

struct Ready {
    ticket: Ticket,
    evidence: Evidence,
    extractor: i64,
}

fn from_optional_blob<const N: usize>(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<[u8; N]>> {
    row.get::<_, Option<Vec<u8>>>(column)?
        .map(|value| value.try_into().map_err(|_| rusqlite::Error::InvalidQuery))
        .transpose()
}

fn observe(
    root: &Root,
    ticket: &Ticket,
    cancel: &Cancellation,
) -> Result<Option<(Evidence, Option<PreviewSource>)>> {
    let (observed_kind, item, source) =
        match observe_index_child(&root.path, root.identity, &ticket.key, cancel) {
            Ok(IndexChildState::Missing) => (0, None, None),
            Ok(IndexChildState::Present {
                kind: FileKind::Directory,
                ..
            })
            | Err(_) => {
                cancel.check()?;
                return Ok(None);
            }
            Ok(IndexChildState::Present {
                kind: FileKind::Regular,
                identity,
            }) => {
                let source = if Kind::of_research_path(&ticket.relative).is_some() {
                    let Ok(source) = open_indexed_preview(
                        &root.path,
                        root.identity,
                        &ticket.relative,
                        ticket.key.directory_identity,
                        identity,
                        cancel,
                    ) else {
                        cancel.check()?;
                        return Ok(None);
                    };
                    Some(source)
                } else {
                    None
                };
                (1, Some(stamp(identity)), source)
            }
            Ok(IndexChildState::Present {
                kind: FileKind::Symlink,
                identity,
            }) => (2, Some(stamp(identity)), None),
            Ok(IndexChildState::Present {
                kind: FileKind::Other,
                identity,
            }) => (3, Some(stamp(identity)), None),
        };
    let version = source
        .as_ref()
        .map(|source| source.version().cache_key_bytes());
    Ok(Some((
        Evidence {
            observed_kind,
            item,
            version,
        },
        source,
    )))
}

fn visible_generation(tx: &Transaction<'_>, scope: &Scope) -> Result<bool> {
    Ok(tx.execute(
        "UPDATE roots SET generation=generation+1 WHERE id=? AND incarnation=? AND generation=?",
        params![scope.id, scope.incarnation.as_slice(), scope.generation],
    )? == 1)
}

fn ticket_is_current(tx: &Transaction<'_>, scope: &Scope, ticket: &Ticket) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM research_work w JOIN roots r ON r.id=w.root_id
           WHERE w.root_id=? AND r.incarnation=? AND w.relative=? AND w.ticket=?)",
        params![
            scope.id,
            scope.incarnation.as_slice(),
            ticket.raw(),
            ticket.token.as_slice()
        ],
        |row| row.get(0),
    )?)
}

fn validate_route(key: &IndexChildKey) -> Result<Option<PathBuf>> {
    let name = key.name.as_bytes();
    let directory = key.directory.as_os_str().as_bytes();
    let normal = |component: &[u8]| {
        !component.is_empty() && !matches!(component, b"." | b"..") && !component.contains(&0)
    };
    if !normal(name)
        || name.contains(&b'/')
        || name.len() > 255
        || directory.len() + name.len() + 1 > 4096
        || (!directory.is_empty()
            && (!directory.split(|byte| *byte == b'/').all(normal)
                || directory.split(|byte| *byte == b'/').count() > RESEARCH_WALK_OPTIONS.depth))
    {
        return Err("Invalid research child observation".into());
    }
    if name.starts_with(b".")
        || directory
            .split(|byte| *byte == b'/')
            .any(|p| p.starts_with(b"."))
    {
        return Ok(None);
    }
    Ok(Some(key.directory.join(&key.name)))
}

impl Store {
    /// Coalesce watcher hints. The child is observed from its verified parent
    /// before extracting or publishing. A hint immediately hides the old hit.
    pub fn enqueue_research_files(
        &mut self,
        root: &Root,
        changes: &[IndexChildKey],
        cancel: &Cancellation,
    ) -> Result<usize> {
        cancel.check()?;
        if changes.len() > MAX_PENDING as usize {
            return Err("Too many research changes for one queue update".into());
        }
        let mut files = BTreeMap::new();
        for key in changes {
            if let Some(relative) = validate_route(key)? {
                files.insert(relative, key.directory_identity);
            }
        }
        if files.is_empty() {
            return Ok(0);
        }
        let scope = self.work_scope(root)?;
        if !scope.is_indexed() {
            return Err("Research root needs an initial rebuild".into());
        }
        let original = limit_database(&self.0, "main", MAX_RESEARCH_CATALOG_BYTES)?;
        let result = self.enqueue_files(&scope, &files, cancel);
        let _ = self
            .0
            .pragma_update(Some("main"), "max_page_count", original);
        result
    }

    fn enqueue_files(
        &mut self,
        scope: &Scope,
        files: &BTreeMap<PathBuf, FileIdentity>,
        cancel: &Cancellation,
    ) -> Result<usize> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !visible_generation(&tx, scope)? {
            return Err("Research scope changed before queuing updates".into());
        }
        // A superseding ticket destroys only its own unpublished checkpoint.
        {
            let mut remove =
                tx.prepare("DELETE FROM research_work WHERE root_id=? AND relative=?")?;
            let mut insert =
                tx.prepare("INSERT INTO research_work(root_id,relative,parent) VALUES (?,?,?)")?;
            for (relative, parent) in files {
                cancel.check()?;
                let relative = relative.as_os_str().as_bytes();
                remove.execute(params![scope.id, relative])?;
                insert.execute(params![scope.id, relative, stamp(*parent).as_slice()])?;
            }
        }
        let pending: i64 = tx.query_row(
            "SELECT count(*) FROM research_work WHERE root_id=?",
            [scope.id],
            |row| row.get(0),
        )?;
        if pending > MAX_PENDING {
            return Err("Research changes need a complete reconciliation".into());
        }
        tx.execute(
            "UPDATE research_reference_roots SET generation=generation+1
             WHERE root_id=? AND generation=?",
            params![scope.id, scope.generation],
        )?;
        tx.execute(
            "UPDATE research_relevance_roots SET generation=generation+1
             WHERE root_id=? AND generation=?",
            params![scope.id, scope.generation],
        )?;
        validate_root(&scope.root)?;
        cancel.check()?;
        tx.commit()?;
        Ok(files.len())
    }

    /// Check whether this exact enabled catalog root has outstanding work.
    pub fn research_pending(&self, root: &Root) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM roots r JOIN research_work w ON w.root_id=r.id
              WHERE r.path=? AND r.identity=?)",
            params![
                root.path.as_os_str().as_bytes(),
                stamp(root.identity).as_slice()
            ],
            |row| row.get(0),
        )?)
    }

    fn work_scope(&self, root: &Root) -> Result<Scope> {
        validate_root(root)?;
        self.scope_at(&root.path)?
            .filter(|scope| scope.root == *root)
            .ok_or_else(|| "Enable the current content root before indexing".into())
    }

    fn has_work_baseline(&self, scope: &Scope) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM research_catalog_size s
               JOIN research_reference_roots m ON m.root_id=s.root_id
               JOIN research_relevance_roots k ON k.root_id=s.root_id
               WHERE s.root_id=? AND m.generation=? AND m.extractor_version=?
                 AND k.generation=m.generation AND k.extractor_version=?)",
            params![
                scope.id,
                scope.generation,
                REFERENCE_EXTRACTOR_REVISION,
                RELEVANCE_EXTRACTOR_REVISION
            ],
            |row| row.get(0),
        )?)
    }

    /// Checkpoint a small group of files with bounded memory. Committed
    /// checkpoints survive a new catalog connection or worker process.
    pub fn checkpoint_research_files(
        &mut self,
        root: &Root,
        cancel: &Cancellation,
    ) -> Result<ResearchWork> {
        cancel.check()?;
        if !self.research_pending(root)? {
            return Ok(ResearchWork::Idle);
        }
        let _permit = Permit::acquire()?;
        let scope = self.work_scope(root)?;
        if !self.has_work_baseline(&scope)? {
            return Ok(ResearchWork::Reconcile);
        }
        let original = limit_database(&self.0, "main", MAX_RESEARCH_CATALOG_BYTES)?;
        let result = self.checkpoint_files(&scope, cancel);
        let _ = self
            .0
            .pragma_update(Some("main"), "max_page_count", original);
        result
    }

    fn checkpoint_files(&mut self, scope: &Scope, cancel: &Cancellation) -> Result<ResearchWork> {
        let (ready, mut used): (i64, i64) = self.0.query_row(
            "SELECT count(*),coalesce(sum(payload_bytes),0) FROM research_ready WHERE root_id=?",
            [scope.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if ready >= BATCH_FILES || used >= BATCH_BYTES {
            return Ok(ResearchWork::Idle);
        }
        let tickets = self
            .0
            .prepare(
                "SELECT w.relative,w.parent,w.ticket FROM research_work w
             WHERE w.root_id=? AND NOT EXISTS (
                 SELECT 1 FROM research_ready s WHERE s.root_id=w.root_id AND s.relative=w.relative)
             ORDER BY w.relative LIMIT ?",
            )?
            .query_map(params![scope.id, BATCH_FILES - ready], Ticket::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let began = Instant::now();
        let mut outcome = ResearchWork::Idle;
        for ticket in tickets {
            cancel.check()?;
            let Some((evidence, source)) = observe(&scope.root, &ticket, cancel)? else {
                return Ok(ResearchWork::Reconcile);
            };
            let payload = source
                .zip(Kind::of_research_path(&ticket.relative))
                .and_then(|(source, kind)| {
                    ResearchPayload::extract(kind, &ticket.relative, source, cancel)
                });
            cancel.check()?;
            let Some((fresh, _)) = observe(&scope.root, &ticket, cancel)? else {
                return Ok(ResearchWork::Reconcile);
            };
            if fresh != evidence {
                return Ok(ResearchWork::Advanced);
            }
            let size = payload
                .as_ref()
                .map_or_else(ResearchPayloadSize::default, |value| {
                    value.size(ticket.raw())
                });
            if size.total > BATCH_BYTES {
                return Err("One research checkpoint exceeds the payload budget".into());
            }
            if used + size.total > BATCH_BYTES {
                break;
            }
            let tx = self
                .0
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !ticket_is_current(&tx, scope, &ticket)? {
                return Ok(ResearchWork::Advanced);
            }
            // A second caller can have checkpointed the same unchanged ticket.
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM research_ready WHERE root_id=? AND relative=?)",
                params![scope.id, ticket.raw()],
                |row| row.get::<_, bool>(0),
            )? {
                return Ok(ResearchWork::Advanced);
            }
            let (now_ready, now_used): (i64, i64) = tx.query_row(
                "SELECT count(*),coalesce(sum(payload_bytes),0) FROM research_ready WHERE root_id=?",
                [scope.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if now_ready >= BATCH_FILES || now_used + size.total > BATCH_BYTES {
                break;
            }
            save_checkpoint(&tx, scope.id, &ticket, &evidence, size, payload)?;
            cancel.check()?;
            tx.commit()?;
            used = now_used + size.total;
            outcome = ResearchWork::Advanced;
            if began.elapsed() >= CHECKPOINT_SLICE {
                break;
            }
        }
        Ok(outcome)
    }

    /// Publish at most one bounded set of ready files and acknowledge their
    /// exact tickets in the same generation change. No extraction happens here.
    pub fn publish_research_files(
        &mut self,
        root: &Root,
        cancel: &Cancellation,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<ResearchWork> {
        cancel.check()?;
        if !self.research_pending(root)? {
            return Ok(ResearchWork::Idle);
        }
        let scope = self.work_scope(root)?;
        if !self.has_work_baseline(&scope)? {
            return Ok(ResearchWork::Reconcile);
        }
        let ready = self
            .0
            .prepare(
                "SELECT w.relative,w.parent,w.ticket,s.observed_kind,s.item,s.version,s.extractor
             FROM research_work w JOIN research_ready s
               ON s.root_id=w.root_id AND s.relative=w.relative
             WHERE w.root_id=? ORDER BY w.relative LIMIT ?",
            )?
            .query_map(params![scope.id, BATCH_FILES], |row| {
                Ok(Ready {
                    ticket: Ticket::from_row(row)?,
                    evidence: Evidence {
                        observed_kind: row.get(3)?,
                        item: from_optional_blob(row, 4)?,
                        version: from_optional_blob(row, 5)?,
                    },
                    extractor: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if ready.is_empty() {
            return Ok(ResearchWork::Idle);
        }
        for item in &ready {
            let Some((current, _)) = observe(root, &item.ticket, cancel)? else {
                return Ok(ResearchWork::Reconcile);
            };
            if item.extractor != EXTRACTOR_REVISION || current != item.evidence {
                self.discard_checkpoint(&scope, &item.ticket)?;
                return Ok(ResearchWork::Advanced);
            }
        }

        self.0.pragma_update(None, "temp_store", "FILE")?;
        self.0.execute_batch(include_str!("research-stage.sql"))?;
        self.0.execute_batch(
            "DROP TABLE IF EXISTS temp.research_batch;
             CREATE TEMP TABLE research_batch(relative BLOB PRIMARY KEY,ticket BLOB NOT NULL)
               WITHOUT ROWID;",
        )?;
        let result =
            limit_database(&self.0, "main", MAX_RESEARCH_CATALOG_BYTES).and_then(|original| {
                let result = self.commit_files(&scope, &ready, cancel, before_publish);
                let _ = self
                    .0
                    .pragma_update(Some("main"), "max_page_count", original);
                result
            });
        let _ = self.0.execute_batch(
            "DROP TABLE temp.research_batch;
             DROP TABLE temp.research_stage_pages;
             DROP TABLE temp.research_stage_references;
             DROP TABLE temp.research_stage_tags;
             DROP TABLE temp.research_stage_names;
             DROP TABLE temp.research_stage;
             DROP TABLE temp.research_stage_root;",
        );
        result
    }

    fn discard_checkpoint(&mut self, scope: &Scope, ticket: &Ticket) -> Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if ticket_is_current(&tx, scope, ticket)? {
            tx.execute(
                "UPDATE research_work SET ticket=randomblob(16) WHERE root_id=? AND relative=?",
                params![scope.id, ticket.raw()],
            )?;
            tx.execute(
                "DELETE FROM research_ready WHERE root_id=? AND relative=?",
                params![scope.id, ticket.raw()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn commit_files(
        &mut self,
        scope: &Scope,
        ready: &[Ready],
        cancel: &Cancellation,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<ResearchWork> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !visible_generation(&tx, scope)? {
            return Ok(ResearchWork::Advanced);
        }
        tx.execute(
            "INSERT INTO research_stage_root(id,reference_extractor,relevance_extractor) VALUES (?,?,?)",
            params![scope.id, REFERENCE_EXTRACTOR_REVISION, RELEVANCE_EXTRACTOR_REVISION],
        )?;
        {
            let mut select = tx.prepare(
                "INSERT INTO research_batch(relative,ticket)
                 SELECT w.relative,w.ticket FROM research_work w JOIN research_ready s
                    ON s.root_id=w.root_id AND s.relative=w.relative
                 WHERE w.root_id=? AND w.relative=? AND w.ticket=? AND s.extractor=?",
            )?;
            for item in ready {
                if select.execute(params![
                    scope.id,
                    item.ticket.raw(),
                    item.ticket.token.as_slice(),
                    EXTRACTOR_REVISION
                ])? != 1
                {
                    return Ok(ResearchWork::Advanced);
                }
            }
        }
        if !update_catalog_size(&tx, scope.id)? {
            return Ok(ResearchWork::Reconcile);
        }
        tx.execute_batch(include_str!("research-work-stage.sql"))?;
        super::upgrade_content_terms_update(&tx)?;
        tx.execute_batch(include_str!("research-publish.sql"))?;
        let acknowledged = tx.execute(
            "DELETE FROM research_work WHERE root_id=?
             AND (relative,ticket) IN (SELECT relative,ticket FROM research_batch)",
            [scope.id],
        )?;
        if acknowledged != ready.len() {
            return Err("Research file work changed before publication".into());
        }
        cancel.check()?;
        before_publish()?;
        validate_root(&scope.root)?;
        for item in ready {
            let Some((current, _)) = observe(&scope.root, &item.ticket, cancel)? else {
                return Ok(ResearchWork::Reconcile);
            };
            if current != item.evidence {
                drop(tx);
                // The old batch never became visible. Retry only this file.
                self.discard_checkpoint(scope, &item.ticket)?;
                return Ok(ResearchWork::Advanced);
            }
        }
        cancel.check()?;
        tx.commit()?;
        Ok(ResearchWork::Advanced)
    }

    pub(super) fn hit_is_pending(&self, root: i64, relative: &Path) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM research_work WHERE root_id=? AND relative=?)",
            params![root, relative.as_os_str().as_bytes()],
            |row| row.get(0),
        )?)
    }
}

fn update_catalog_size(tx: &Transaction<'_>, root: i64) -> Result<bool> {
    let (new_count, new_bytes, old_count, old_bytes): (i64, i64, i64, i64) = tx.query_row(
        "SELECT count(s.folded),coalesce(sum(s.payload_bytes),0),count(d.id),
                coalesce(sum(length(CAST(d.title AS BLOB)) + length(CAST(d.detail AS BLOB))
                  + length(CAST(d.folded AS BLOB)) + length(d.relative)
                  + coalesce(p.text_bytes,0) + coalesce(ref.payload_bytes,0)
                  + coalesce(ks.payload_bytes,0)),0)
         FROM research_batch b JOIN research_ready s ON s.relative=b.relative AND s.root_id=?1
         LEFT JOIN docs d ON d.root_id=?1 AND d.relative=b.relative
         LEFT JOIN research_pdf p ON p.document_id=d.id
         LEFT JOIN research_reference_sets ref ON ref.document_id=d.id
           AND ref.file_version=d.version AND ref.extractor_version=?2
         LEFT JOIN research_key_sets ks ON ks.document_id=d.id AND ks.file_version=d.version",
        params![root, REFERENCE_EXTRACTOR_REVISION],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let documents = new_count - old_count;
    let payload = new_bytes - old_bytes;
    Ok(tx.execute(
        "UPDATE research_catalog_size SET documents=documents+?1,payload_bytes=payload_bytes+?2
         WHERE root_id=?3 AND documents+?1 BETWEEN 0 AND ?4
                          AND payload_bytes+?2 BETWEEN 0 AND ?5",
        params![
            documents,
            payload,
            root,
            MAX_RESEARCH_DOCS as i64,
            MAX_RESEARCH_BYTES as i64
        ],
    )? == 1)
}

fn save_checkpoint(
    tx: &Transaction<'_>,
    root: i64,
    ticket: &Ticket,
    evidence: &Evidence,
    size: ResearchPayloadSize,
    payload: Option<ResearchPayload>,
) -> Result<()> {
    let (pages, examined, text_pages, truncated) = match payload.as_ref().and_then(|p| p.coverage) {
        Some(PdfCoverage::Extracted {
            page_count,
            examined_pages,
            text_pages,
            truncated,
        }) => (Some(page_count), examined_pages, text_pages, truncated),
        _ => (None, 0, 0, false),
    };
    let relative = ticket.raw();
    tx.execute(
        "INSERT INTO research_ready
           (root_id,relative,extractor,observed_kind,item,version,kind,title,detail,folded,enriched,
            page_count,examined_pages,text_pages,pdf_truncated,pdf_bytes,reference_bytes,payload_bytes)
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            root, relative, EXTRACTOR_REVISION, evidence.observed_kind,
            evidence.item.as_ref().map(|value| value.as_slice()),
            evidence.version.as_ref().map(|value| value.as_slice()),
            Kind::of_research_path(&ticket.relative).map(|kind| kind as i64),
            payload.as_ref().map(|value| value.title.as_str()),
            payload.as_ref().map(|value| value.detail.as_str()),
            payload.as_ref().map(|value| value.folded.as_str()),
            payload.as_ref().map(|value| value.enriched),
            pages, examined, text_pages, truncated, size.pdf, size.references, size.total,
        ],
    )?;
    if let Some(payload) = payload {
        let mut pages = tx.prepare(
            "INSERT INTO research_ready_pages(root_id,relative,page,plain) VALUES (?,?,?,?)",
        )?;
        for page in payload.pages {
            pages.execute(params![root, relative, page.page, page.text])?;
        }
        let mut references = tx.prepare(
            "INSERT INTO research_ready_references(root_id,relative,kind,target,byte_start,byte_end)
             VALUES (?,?,?,?,?,?)",
        )?;
        for entry in payload.references.into_iter().flatten() {
            references.execute(params![
                root,
                relative,
                reference_kind_sql(entry.kind),
                entry.id,
                entry.range.start as u32,
                entry.range.end as u32,
            ])?;
        }
        let mut tags =
            tx.prepare("INSERT INTO research_ready_tags(root_id,relative,tag) VALUES (?,?,?)")?;
        for tag in payload.tags {
            tags.execute(params![root, relative, tag])?;
        }
        let mut names = tx.prepare(
            "INSERT INTO research_ready_names(root_id,relative,field,key) VALUES (?,?,?,?)",
        )?;
        for name in payload.names {
            names.execute(params![root, relative, name.field as i64, name.key])?;
        }
    }
    Ok(())
}
