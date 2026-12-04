DROP TABLE IF EXISTS temp.research_stage_pages;
DROP TABLE IF EXISTS temp.research_stage;
DROP TABLE IF EXISTS temp.research_stage_root;

CREATE TEMP TABLE research_stage_root (id INTEGER NOT NULL);

CREATE TEMP TABLE research_stage (
    relative BLOB PRIMARY KEY,
    parent BLOB NOT NULL,
    item BLOB NOT NULL,
    version BLOB NOT NULL,
    kind INTEGER NOT NULL,
    title TEXT,
    detail TEXT,
    folded TEXT,
    enriched INTEGER,
    page_count INTEGER,
    examined_pages INTEGER,
    text_pages INTEGER,
    pdf_truncated INTEGER,
    pdf_bytes INTEGER
) WITHOUT ROWID;

CREATE TEMP TABLE research_stage_pages (
    relative BLOB NOT NULL,
    page INTEGER NOT NULL,
    plain TEXT NOT NULL,
    PRIMARY KEY (relative, page)
) WITHOUT ROWID;
