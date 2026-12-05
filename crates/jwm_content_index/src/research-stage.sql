DROP TABLE IF EXISTS temp.research_stage_pages;
DROP TABLE IF EXISTS temp.research_stage_references;
DROP TABLE IF EXISTS temp.research_stage_tags;
DROP TABLE IF EXISTS temp.research_stage_names;
DROP TABLE IF EXISTS temp.research_stage;
DROP TABLE IF EXISTS temp.research_stage_root;

CREATE TEMP TABLE research_stage_root (
    id INTEGER NOT NULL,
    reference_extractor INTEGER NOT NULL,
    relevance_extractor INTEGER NOT NULL
);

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
    pdf_bytes INTEGER,
    reference_bytes INTEGER
) WITHOUT ROWID;

CREATE TEMP TABLE research_stage_pages (
    relative BLOB NOT NULL,
    page INTEGER NOT NULL,
    plain TEXT NOT NULL,
    PRIMARY KEY (relative, page)
) WITHOUT ROWID;

CREATE TEMP TABLE research_stage_references (
    relative BLOB NOT NULL,
    kind INTEGER NOT NULL,
    target TEXT NOT NULL,
    byte_start INTEGER NOT NULL,
    byte_end INTEGER NOT NULL,
    PRIMARY KEY (relative, byte_start, byte_end, kind, target)
) WITHOUT ROWID;

CREATE TEMP TABLE research_stage_tags (
    relative BLOB NOT NULL,
    tag TEXT NOT NULL,
    PRIMARY KEY (relative, tag)
) WITHOUT ROWID;

CREATE TEMP TABLE research_stage_names (
    relative BLOB NOT NULL,
    field INTEGER NOT NULL,
    key TEXT NOT NULL,
    PRIMARY KEY (relative,field,key)
) WITHOUT ROWID;
