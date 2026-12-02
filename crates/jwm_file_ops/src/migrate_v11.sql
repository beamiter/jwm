CREATE TABLE tree_copy_stage(
    operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
    gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 1 AND 63),
    source_parent BLOB NOT NULL CHECK(typeof(source_parent)='blob' AND length(source_parent)=16),
    wrapper_name BLOB NOT NULL CHECK(typeof(wrapper_name)='blob' AND length(wrapper_name) BETWEEN 1 AND 255),
    wrapper_identity BLOB NOT NULL CHECK(typeof(wrapper_identity)='blob' AND length(wrapper_identity)=16),
    tree_identity BLOB NOT NULL CHECK(typeof(tree_identity)='blob' AND length(tree_identity)=16),
    work_identity BLOB NOT NULL CHECK(typeof(work_identity)='blob' AND length(work_identity)=16),
    manifest BLOB NOT NULL CHECK(typeof(manifest)='blob' AND length(manifest)=32),
    entries INTEGER NOT NULL CHECK(entries BETWEEN 0 AND 160000),
    completed INTEGER NOT NULL CHECK(completed BETWEEN 0 AND entries),
    prefix_digest BLOB NOT NULL CHECK(typeof(prefix_digest)='blob' AND length(prefix_digest)=32),
    candidate BLOB CHECK(candidate IS NULL OR (typeof(candidate)='blob' AND length(candidate)=16 AND completed<entries)),
    generation INTEGER NOT NULL DEFAULT 0 CHECK(generation BETWEEN 0 AND 4294967295),
    synced INTEGER NOT NULL DEFAULT 0 CHECK(synced IN (0,1) AND (synced=0 OR (completed=entries AND candidate IS NULL)))
);
PRAGMA user_version=11;
