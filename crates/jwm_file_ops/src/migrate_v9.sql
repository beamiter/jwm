CREATE TABLE copy_sync_receipt(
    operation_id INTEGER PRIMARY KEY REFERENCES copy_publication(operation_id) ON DELETE CASCADE,
    gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 1 AND 63),
    generation INTEGER NOT NULL CHECK(generation BETWEEN 0 AND 4294967295),
    observation BLOB CHECK(observation IS NULL OR (typeof(observation)='blob' AND length(observation)=76)),
    FOREIGN KEY(operation_id) REFERENCES copy_staging(operation_id)
);
PRAGMA user_version=9;
