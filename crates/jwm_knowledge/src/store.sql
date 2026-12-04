CREATE TABLE spaces (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    root_revision INTEGER NOT NULL DEFAULT 0 CHECK (root_revision >= 0)
) STRICT;

CREATE TABLE roots (
    id INTEGER PRIMARY KEY,
    path BLOB NOT NULL,
    identity BLOB NOT NULL,
    UNIQUE (path, identity)
) STRICT;

CREATE TABLE space_roots (
    space_id INTEGER NOT NULL REFERENCES spaces(id),
    root_id INTEGER NOT NULL REFERENCES roots(id),
    PRIMARY KEY (space_id, root_id)
) STRICT;

CREATE TABLE documents (
    id TEXT PRIMARY KEY,
    notes_id TEXT UNIQUE,
    current_path BLOB NOT NULL UNIQUE,
    source_identity BLOB NOT NULL
) STRICT;

CREATE TABLE versions (
    id INTEGER PRIMARY KEY,
    document_id TEXT NOT NULL REFERENCES documents(id),
    fingerprint BLOB NOT NULL,
    captured_path BLOB NOT NULL,
    UNIQUE (document_id, fingerprint, captured_path)
) STRICT;

CREATE TABLE space_documents (
    space_id INTEGER NOT NULL REFERENCES spaces(id),
    document_id TEXT NOT NULL REFERENCES documents(id),
    reading_state INTEGER NOT NULL DEFAULT 0 CHECK (reading_state BETWEEN 0 AND 2),
    PRIMARY KEY (space_id, document_id)
) STRICT;

CREATE TABLE collections (
    id INTEGER PRIMARY KEY,
    space_id INTEGER NOT NULL REFERENCES spaces(id),
    name TEXT NOT NULL,
    UNIQUE (space_id, name),
    UNIQUE (space_id, id)
) STRICT;

CREATE TABLE memberships (
    space_id INTEGER NOT NULL,
    collection_id INTEGER NOT NULL,
    document_id TEXT NOT NULL,
    PRIMARY KEY (space_id, collection_id, document_id),
    FOREIGN KEY (space_id, collection_id) REFERENCES collections(space_id, id),
    FOREIGN KEY (space_id, document_id) REFERENCES space_documents(space_id, document_id)
        ON DELETE CASCADE
) STRICT;

CREATE TABLE excerpts (
    id TEXT PRIMARY KEY,
    space_id INTEGER NOT NULL REFERENCES spaces(id),
    version_id INTEGER NOT NULL REFERENCES versions(id),
    anchor_json TEXT NOT NULL,
    comment TEXT NOT NULL,
    anchor_kind TEXT NOT NULL DEFAULT 'text' CHECK (anchor_kind IN ('text', 'pdf-page'))
) STRICT;

CREATE INDEX excerpts_space_version ON excerpts(space_id, version_id);
