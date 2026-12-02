CREATE TABLE move_regular_transfer(
    operation_id INTEGER PRIMARY KEY REFERENCES copy_staging(operation_id) ON DELETE CASCADE,
    gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 1 AND 63),
    destination BLOB CHECK(destination IS NULL OR (typeof(destination)='blob' AND length(destination)=76)),
    source_retired INTEGER NOT NULL DEFAULT 0 CHECK(source_retired IN (0,1)),
    CHECK(source_retired=0 OR destination IS NOT NULL)
);
PRAGMA user_version=10;
