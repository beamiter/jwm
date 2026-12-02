ALTER TABLE namespace_reversal_link ADD COLUMN publication_required INTEGER NOT NULL DEFAULT 0
    CHECK(publication_required IN (0,1));
CREATE TABLE namespace_reversal_sync(
    operation_id INTEGER PRIMARY KEY REFERENCES namespace_reversal_link(operation_id) ON DELETE CASCADE,
    original_parent BLOB NOT NULL CHECK(typeof(original_parent)='blob' AND length(original_parent)=16),
    observation BLOB NOT NULL CHECK(typeof(observation)='blob' AND length(observation)=76)
);
PRAGMA user_version=7;
