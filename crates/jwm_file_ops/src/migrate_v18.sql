CREATE TABLE restaging_attempt(
 operation_id INTEGER NOT NULL REFERENCES operations(id) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 1 AND 64),
 old_generation INTEGER NOT NULL CHECK(old_generation BETWEEN 0 AND 4294967294),
 new_generation INTEGER NOT NULL CHECK(new_generation=old_generation+1),
 gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 0 AND 63),
 previous_state INTEGER NOT NULL CHECK(previous_state IN (2,3,7)),
 previous_wrapper BLOB NOT NULL CHECK(typeof(previous_wrapper)='blob' AND length(previous_wrapper) BETWEEN 1 AND 255),
 evidence BLOB NOT NULL CHECK(typeof(evidence)='blob' AND length(evidence) BETWEEN 8 AND 32768),
 replaced_at INTEGER NOT NULL,
 PRIMARY KEY(operation_id,ordinal)
) WITHOUT ROWID;
PRAGMA user_version=18;
