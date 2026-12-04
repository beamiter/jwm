CREATE TABLE IF NOT EXISTS note_creations (
    space_id INTEGER NOT NULL REFERENCES spaces(id),
    root_path BLOB NOT NULL,
    root_identity BLOB NOT NULL,
    filename TEXT NOT NULL,
    document TEXT NOT NULL UNIQUE,
    collection_id INTEGER,
    staging_identity BLOB NOT NULL CHECK (length(staging_identity) = 29),
    candidate BLOB NOT NULL CHECK (length(candidate) = 29),
    version_id INTEGER REFERENCES versions(id),
    PRIMARY KEY (space_id, root_path, root_identity, filename)
) STRICT;
