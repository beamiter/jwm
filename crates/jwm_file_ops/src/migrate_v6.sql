CREATE TABLE namespace_reversal_proof(
    operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
    original_parent BLOB NOT NULL CHECK(typeof(original_parent)='blob' AND length(original_parent)=16),
    observation BLOB NOT NULL CHECK(typeof(observation)='blob' AND length(observation)=76)
);
CREATE TABLE namespace_reversal_link(
    operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
    root_id INTEGER NOT NULL CHECK(root_id>0 AND root_id<operation_id),
    previous_id INTEGER NOT NULL CHECK(previous_id>=root_id AND previous_id<operation_id),
    direction INTEGER NOT NULL CHECK(direction IN (0,1))
);
CREATE INDEX namespace_reversal_root ON namespace_reversal_link(root_id,operation_id);
PRAGMA user_version=6;
