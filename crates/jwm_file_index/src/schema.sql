PRAGMA trusted_schema=OFF;
PRAGMA temp_store=MEMORY;
PRAGMA foreign_keys=ON;
CREATE TABLE roots(
    id INTEGER PRIMARY KEY,
    incarnation BLOB NOT NULL UNIQUE CHECK (typeof(incarnation) = 'blob' AND length(incarnation)=16),
    raw_root BLOB NOT NULL UNIQUE CHECK (typeof(raw_root) = 'blob' AND length(raw_root) BETWEEN 1 AND 4096),
    root_identity BLOB NOT NULL CHECK (typeof(root_identity) = 'blob' AND length(root_identity)=16),
    enabled INTEGER NOT NULL CHECK (enabled in (0, 1)),
    generation INTEGER NOT NULL CHECK (generation >= 0),
    entry_count INTEGER NOT NULL DEFAULT 0,
    path_bytes INTEGER NOT NULL DEFAULT 0,
    max_entries INTEGER, max_dirs INTEGER, max_depth INTEGER, show_hidden INTEGER
);
CREATE TABLE entries(
    id INTEGER PRIMARY KEY,
    root_id INTEGER NOT NULL REFERENCES roots(id) ON DELETE CASCADE,
    raw_key BLOB NOT NULL CHECK (typeof(raw_key) = 'blob'),
    parent_key BLOB NOT NULL,
    depth INTEGER NOT NULL,
    folded TEXT NOT NULL,
    item_identity BLOB NOT NULL CHECK (typeof(item_identity) = 'blob' AND length(item_identity)=16),
    parent_identity BLOB NOT NULL CHECK (typeof(parent_identity) = 'blob' AND length(parent_identity)=16),
    directory INTEGER NOT NULL CHECK (directory in (0, 1)),
    regular INTEGER NOT NULL CHECK (regular in (0, 1)),
    bytes INTEGER CHECK (bytes IS NULL OR (regular AND bytes>=0)),
    mtime_sec INTEGER,
    mtime_nsec INTEGER CHECK (mtime_nsec BETWEEN 0 AND 999999999),
    CHECK ((mtime_sec IS NULL) = (mtime_nsec IS NULL)),
    UNIQUE (root_id, raw_key)
);
CREATE INDEX entries_by_parent ON entries(root_id, parent_key);
CREATE INDEX entries_by_identity ON entries(root_id, item_identity);
CREATE VIRTUAL TABLE names USING fts5(
    folded, content='entries', content_rowid='id', tokenize='trigram case_sensitive 1'
);
