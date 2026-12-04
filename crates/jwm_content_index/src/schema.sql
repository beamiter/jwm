PRAGMA foreign_keys = ON;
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
CREATE VIRTUAL TABLE IF NOT EXISTS content_terms USING fts5(
    folded, content='docs', content_rowid='id', tokenize='trigram case_sensitive 1'
);
CREATE TRIGGER IF NOT EXISTS docs_insert AFTER INSERT ON docs BEGIN
    INSERT INTO content_terms(rowid, folded) VALUES (new.id, new.folded);
END;
CREATE TRIGGER IF NOT EXISTS docs_delete AFTER DELETE ON docs BEGIN
    INSERT INTO content_terms(content_terms, rowid, folded) VALUES ('delete', old.id, old.folded);
END;
CREATE TRIGGER IF NOT EXISTS docs_update AFTER UPDATE ON docs BEGIN
    INSERT INTO content_terms(content_terms, rowid, folded) VALUES ('delete', old.id, old.folded);
    INSERT INTO content_terms(rowid, folded) VALUES (new.id, new.folded);
END;
