CREATE TABLE copy_staging(
    operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
    source_parent BLOB NOT NULL CHECK(typeof(source_parent)='blob' AND length(source_parent)=16),
    directory_name BLOB NOT NULL CHECK(typeof(directory_name)='blob' AND length(directory_name) BETWEEN 1 AND 255),
    directory_identity BLOB NOT NULL CHECK(typeof(directory_identity)='blob' AND length(directory_identity)=16),
    payload_identity BLOB NOT NULL CHECK(typeof(payload_identity)='blob' AND length(payload_identity)=16),
    source_observation BLOB NOT NULL CHECK(typeof(source_observation)='blob' AND length(source_observation)=76),
    synced_bytes INTEGER NOT NULL CHECK(synced_bytes>=0),
    generation INTEGER NOT NULL DEFAULT 0 CHECK(generation BETWEEN 0 AND 4294967295)
);
PRAGMA user_version=8;
