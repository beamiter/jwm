CREATE TABLE move_tree_transfer(
    operation_id INTEGER PRIMARY KEY REFERENCES tree_copy_stage(operation_id) ON DELETE CASCADE,
    source BLOB NOT NULL CHECK(typeof(source)='blob' AND length(source)=76),
    source_retired INTEGER NOT NULL DEFAULT 0 CHECK(source_retired IN (0,1))
);
PRAGMA user_version=13;
