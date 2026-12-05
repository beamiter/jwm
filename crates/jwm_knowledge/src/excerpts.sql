CREATE TABLE excerpts (
    id TEXT PRIMARY KEY,
    space_id INTEGER NOT NULL REFERENCES spaces(id),
    version_id INTEGER NOT NULL REFERENCES versions(id),
    anchor_json TEXT NOT NULL,
    comment TEXT NOT NULL,
    anchor_kind TEXT NOT NULL DEFAULT 'text'
        CHECK (anchor_kind IN ('text', 'pdf-page', 'image-region', 'media-time'))
) STRICT;

CREATE INDEX excerpts_space_version ON excerpts(space_id, version_id);
