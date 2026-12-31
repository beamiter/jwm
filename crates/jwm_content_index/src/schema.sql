CREATE TABLE IF NOT EXISTS roots (
    id INTEGER PRIMARY KEY,
    path BLOB NOT NULL UNIQUE,
    identity BLOB NOT NULL,
    incarnation BLOB NOT NULL DEFAULT (randomblob(16)),
    generation INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS docs (
    id INTEGER PRIMARY KEY,
    root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    relative BLOB NOT NULL,
    parent BLOB NOT NULL,
    item BLOB NOT NULL,
    version BLOB NOT NULL,
    kind INTEGER NOT NULL,
    title TEXT NOT NULL,
    detail TEXT NOT NULL,
    folded TEXT NOT NULL,
    enriched INTEGER NOT NULL,
    UNIQUE(root_id, relative)
);
CREATE TABLE IF NOT EXISTS research_pdf (
    document_id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE,
    page_count INTEGER,
    examined_pages INTEGER NOT NULL,
    text_pages INTEGER NOT NULL,
    truncated INTEGER NOT NULL,
    text_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS research_pdf_pages (
    document_id INTEGER NOT NULL REFERENCES research_pdf(document_id) ON DELETE CASCADE,
    page INTEGER NOT NULL,
    plain TEXT NOT NULL,
    PRIMARY KEY (document_id, page)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS research_reference_roots (
    root_id INTEGER PRIMARY KEY REFERENCES roots(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    extractor_version INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS research_reference_sets (
    document_id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE,
    extractor_version INTEGER NOT NULL,
    file_version BLOB NOT NULL,
    payload_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS research_references (
    document_id INTEGER NOT NULL REFERENCES research_reference_sets(document_id) ON DELETE CASCADE,
    kind INTEGER NOT NULL,
    target TEXT NOT NULL,
    byte_start INTEGER NOT NULL,
    byte_end INTEGER NOT NULL,
    PRIMARY KEY (document_id, byte_start, byte_end, kind, target)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS research_reference_target
ON research_references(kind, target, document_id, byte_start);
CREATE TABLE IF NOT EXISTS research_tags (
    document_id INTEGER NOT NULL REFERENCES research_reference_sets(document_id) ON DELETE CASCADE,
    tag TEXT NOT NULL,
    PRIMARY KEY (document_id, tag)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS research_tag_lookup ON research_tags(tag, document_id);
CREATE TABLE IF NOT EXISTS research_relevance_roots (
    root_id INTEGER PRIMARY KEY REFERENCES roots(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    extractor_version INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS research_key_sets (
    document_id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE,
    file_version BLOB NOT NULL,
    payload_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS research_name_keys (
    root_id INTEGER NOT NULL,
    field INTEGER NOT NULL,
    key TEXT NOT NULL,
    relative BLOB NOT NULL,
    document_id INTEGER NOT NULL REFERENCES research_key_sets(document_id) ON DELETE CASCADE,
    PRIMARY KEY (root_id,field,key,relative)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS research_name_keys_document ON research_name_keys(document_id,key);
CREATE VIRTUAL TABLE IF NOT EXISTS content_terms USING fts5(
    folded, content='docs', content_rowid='id', tokenize='trigram case_sensitive 1'
);
CREATE TRIGGER IF NOT EXISTS docs_insert AFTER INSERT ON docs BEGIN
    INSERT INTO content_terms(rowid, folded) VALUES (new.id, new.folded);
END;
CREATE TRIGGER IF NOT EXISTS docs_delete AFTER DELETE ON docs BEGIN
    INSERT INTO content_terms(content_terms, rowid, folded) VALUES ('delete', old.id, old.folded);
END;
CREATE TRIGGER IF NOT EXISTS docs_update AFTER UPDATE ON docs
WHEN new.id <> old.id OR new.folded <> old.folded BEGIN
    INSERT INTO content_terms(content_terms, rowid, folded) VALUES ('delete', old.id, old.folded);
    INSERT INTO content_terms(rowid, folded) VALUES (new.id, new.folded);
END;
CREATE VIRTUAL TABLE IF NOT EXISTS question_en USING fts5(
    folded, content='docs', content_rowid='id', tokenize='porter unicode61 remove_diacritics 0'
);
CREATE TRIGGER IF NOT EXISTS docs_question_en_insert AFTER INSERT ON docs BEGIN
    INSERT INTO question_en(rowid,folded) VALUES(new.id,new.folded);
END;
CREATE TRIGGER IF NOT EXISTS docs_question_en_delete AFTER DELETE ON docs BEGIN
    INSERT INTO question_en(question_en,rowid,folded) VALUES('delete',old.id,old.folded);
END;
CREATE TRIGGER IF NOT EXISTS docs_question_en_update AFTER UPDATE OF folded ON docs
WHEN new.folded <> old.folded BEGIN
    INSERT INTO question_en(question_en,rowid,folded) VALUES('delete',old.id,old.folded);
    INSERT INTO question_en(rowid,folded) VALUES(new.id,new.folded);
END;
CREATE VIRTUAL TABLE IF NOT EXISTS question_cjk USING fts5(
    tokens, content='', contentless_delete=1, tokenize='unicode61 remove_diacritics 0'
);
CREATE TRIGGER IF NOT EXISTS docs_question_cjk_delete AFTER DELETE ON docs BEGIN
    DELETE FROM question_cjk WHERE rowid=old.id;
END;
CREATE TRIGGER IF NOT EXISTS docs_question_cjk_update AFTER UPDATE OF folded, version ON docs
WHEN new.folded <> old.folded OR new.version <> old.version BEGIN
    DELETE FROM question_cjk WHERE rowid=old.id;
END;
