CREATE TABLE index_refresh_jobs (
    space_id INTEGER NOT NULL,
    root_id INTEGER NOT NULL,
    request TEXT NOT NULL CHECK (length(request) = 32),
    PRIMARY KEY (space_id, root_id),
    FOREIGN KEY (space_id, root_id) REFERENCES space_roots(space_id, root_id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
