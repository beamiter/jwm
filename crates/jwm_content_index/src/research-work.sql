CREATE TABLE IF NOT EXISTS research_catalog_size (
    root_id INTEGER PRIMARY KEY REFERENCES roots(id) ON DELETE CASCADE,
    documents INTEGER NOT NULL,
    payload_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS research_work (
    root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    relative BLOB NOT NULL,
    parent BLOB NOT NULL,
    ticket BLOB NOT NULL DEFAULT (randomblob(16)),
    PRIMARY KEY (root_id,relative)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS research_ready (
    root_id INTEGER NOT NULL,
    relative BLOB NOT NULL,
    extractor INTEGER NOT NULL,
    observed_kind INTEGER NOT NULL,
    item BLOB,
    version BLOB,
    kind INTEGER,
    title TEXT,
    detail TEXT,
    folded TEXT,
    enriched INTEGER,
    page_count INTEGER,
    examined_pages INTEGER,
    text_pages INTEGER,
    pdf_truncated INTEGER,
    pdf_bytes INTEGER,
    reference_bytes INTEGER,
    payload_bytes INTEGER NOT NULL,
    PRIMARY KEY (root_id,relative),
    FOREIGN KEY (root_id,relative) REFERENCES research_work(root_id,relative) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS research_ready_pages (
    root_id INTEGER NOT NULL,
    relative BLOB NOT NULL,
    page INTEGER NOT NULL,
    plain TEXT NOT NULL,
    PRIMARY KEY (root_id,relative,page),
    FOREIGN KEY (root_id,relative) REFERENCES research_ready(root_id,relative) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS research_ready_references (
    root_id INTEGER NOT NULL,
    relative BLOB NOT NULL,
    kind INTEGER NOT NULL,
    target TEXT NOT NULL,
    byte_start INTEGER NOT NULL,
    byte_end INTEGER NOT NULL,
    PRIMARY KEY (root_id,relative,byte_start,byte_end,kind,target),
    FOREIGN KEY (root_id,relative) REFERENCES research_ready(root_id,relative) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS research_ready_tags (
    root_id INTEGER NOT NULL,
    relative BLOB NOT NULL,
    tag TEXT NOT NULL,
    PRIMARY KEY (root_id,relative,tag),
    FOREIGN KEY (root_id,relative) REFERENCES research_ready(root_id,relative) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS research_ready_names (
    root_id INTEGER NOT NULL,
    relative BLOB NOT NULL,
    field INTEGER NOT NULL,
    key TEXT NOT NULL,
    PRIMARY KEY (root_id,relative,field,key),
    FOREIGN KEY (root_id,relative) REFERENCES research_ready(root_id,relative) ON DELETE CASCADE
) WITHOUT ROWID;
