CREATE TABLE held_restaging(
 operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
 generation INTEGER NOT NULL CHECK(generation BETWEEN 1 AND 4294967295),
 hold_path BLOB NOT NULL CHECK(typeof(hold_path)='blob' AND length(hold_path) BETWEEN 1 AND 4096),
 identity BLOB NOT NULL CHECK(typeof(identity)='blob' AND length(identity)=16),
 original_parent BLOB NOT NULL CHECK(typeof(original_parent)='blob' AND length(original_parent)=16),
 hold_parent BLOB NOT NULL CHECK(typeof(hold_parent)='blob' AND length(hold_parent)=16),
 held BLOB NOT NULL CHECK(typeof(held)='blob' AND length(held)=76),
 tree_manifest BLOB CHECK(tree_manifest IS NULL OR (typeof(tree_manifest)='blob' AND length(tree_manifest)=32)),
 content_sha256 BLOB CHECK(content_sha256 IS NULL OR (typeof(content_sha256)='blob' AND length(content_sha256)=32)),
 bound INTEGER NOT NULL DEFAULT 0 CHECK(bound IN (0,1)),
 CHECK(tree_manifest IS NULL OR content_sha256 IS NULL)
);
-- Cleanup receipts deliberately outlive both the operation and its attempt.
-- A crash after terminal pruning must not erase the last exact cleanup witness.
CREATE TABLE superseded_tree_retirement(
 operation_id INTEGER NOT NULL CHECK(operation_id>0),
 ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 1 AND 64),
 name BLOB NOT NULL CHECK(typeof(name)='blob' AND length(name) BETWEEN 1 AND 64),
 identity BLOB NOT NULL CHECK(typeof(identity)='blob' AND length(identity)=16),
 digest BLOB NOT NULL CHECK(typeof(digest)='blob' AND length(digest)=32),
 bytes INTEGER NOT NULL CHECK(bytes BETWEEN 1 AND 83886080),
 members INTEGER NOT NULL CHECK(members BETWEEN 0 AND 160000),
 PRIMARY KEY(operation_id,ordinal)
) WITHOUT ROWID;
PRAGMA user_version=19;
