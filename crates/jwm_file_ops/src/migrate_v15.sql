CREATE TABLE move_regular_retirement(
 operation_id INTEGER PRIMARY KEY REFERENCES move_regular_transfer(operation_id) ON DELETE CASCADE,
 gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 1 AND 63),
 generation INTEGER NOT NULL CHECK(generation BETWEEN 0 AND 4294967295),
 source BLOB NOT NULL CHECK(typeof(source)='blob' AND length(source)=76),
 held BLOB NOT NULL CHECK(typeof(held)='blob' AND length(held)=76),
 output BLOB NOT NULL CHECK(typeof(output)='blob' AND length(output)=76),
 original_parent BLOB NOT NULL CHECK(typeof(original_parent)='blob' AND length(original_parent)=16),
 hold_parent BLOB NOT NULL CHECK(typeof(hold_parent)='blob' AND length(hold_parent)=16),
 destination_parent BLOB NOT NULL CHECK(typeof(destination_parent)='blob' AND length(destination_parent)=16),
 content BLOB NOT NULL CHECK(typeof(content)='blob' AND length(content)=32)
);
PRAGMA user_version=15;
