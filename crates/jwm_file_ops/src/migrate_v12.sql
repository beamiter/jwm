CREATE TABLE tree_copy_member_stage(
    operation_id INTEGER PRIMARY KEY REFERENCES tree_copy_stage(operation_id) ON DELETE CASCADE,
    member_index INTEGER NOT NULL CHECK(member_index BETWEEN 0 AND 159999),
    source_parent BLOB NOT NULL CHECK(typeof(source_parent)='blob' AND length(source_parent)=16),
    staging_name BLOB NOT NULL CHECK(typeof(staging_name)='blob' AND length(staging_name) BETWEEN 1 AND 255),
    staging_identity BLOB NOT NULL CHECK(typeof(staging_identity)='blob' AND length(staging_identity)=16),
    payload_identity BLOB NOT NULL CHECK(typeof(payload_identity)='blob' AND length(payload_identity)=16),
    source_observation BLOB NOT NULL CHECK(typeof(source_observation)='blob' AND length(source_observation)=76),
    synced_bytes INTEGER NOT NULL CHECK(synced_bytes>=0),
    gate INTEGER NOT NULL CHECK(gate IN (0,1)),
    synced BLOB CHECK(synced IS NULL OR (gate=1 AND typeof(synced)='blob' AND length(synced)=76))
);
PRAGMA user_version=12;
