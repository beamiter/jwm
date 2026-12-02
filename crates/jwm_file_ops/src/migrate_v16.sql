CREATE TABLE move_symlink_transfer(
 operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
 gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 1 AND 63),
 generation INTEGER NOT NULL DEFAULT 0 CHECK(generation BETWEEN 0 AND 4294967295),
 source BLOB NOT NULL CHECK(typeof(source)='blob' AND length(source)=76),
 source_parent BLOB NOT NULL CHECK(typeof(source_parent)='blob' AND length(source_parent)=16),
 destination_parent BLOB NOT NULL CHECK(typeof(destination_parent)='blob' AND length(destination_parent)=16),
 target BLOB NOT NULL CHECK(typeof(target)='blob' AND length(target) BETWEEN 1 AND 4095),
 wrapper_name BLOB NOT NULL CHECK(typeof(wrapper_name)='blob' AND length(wrapper_name) BETWEEN 1 AND 255),
 wrapper_identity BLOB NOT NULL CHECK(typeof(wrapper_identity)='blob' AND length(wrapper_identity)=16),
 candidate BLOB NOT NULL CHECK(typeof(candidate)='blob' AND length(candidate)=76),
 destination BLOB CHECK(destination IS NULL OR (typeof(destination)='blob' AND length(destination)=76)),
 retirement_held BLOB CHECK(retirement_held IS NULL OR (typeof(retirement_held)='blob' AND length(retirement_held)=76)),
 retirement_parent BLOB CHECK(retirement_parent IS NULL OR (typeof(retirement_parent)='blob' AND length(retirement_parent)=16)),
 source_retired INTEGER NOT NULL DEFAULT 0 CHECK(source_retired IN (0,1)),
 CHECK((retirement_held IS NULL)=(retirement_parent IS NULL)),
 CHECK(retirement_held IS NULL OR destination IS NOT NULL),
 CHECK(source_retired=0 OR retirement_held IS NOT NULL)
);
PRAGMA user_version=16;
