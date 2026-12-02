CREATE TABLE move_tree_retirement(
 operation_id INTEGER PRIMARY KEY REFERENCES move_tree_transfer(operation_id) ON DELETE CASCADE,
 name BLOB NOT NULL CHECK(typeof(name)='blob' AND length(name) BETWEEN 1 AND 64),
 identity BLOB NOT NULL CHECK(typeof(identity)='blob' AND length(identity)=16),
 digest BLOB NOT NULL CHECK(typeof(digest)='blob' AND length(digest)=32),
 bytes INTEGER NOT NULL CHECK(bytes BETWEEN 1 AND 83886080),
 members INTEGER NOT NULL CHECK(members BETWEEN 0 AND 160000),
 cursor BLOB NOT NULL CHECK(typeof(cursor)='blob' AND length(cursor) BETWEEN 17 AND 205),
 cursor_revision INTEGER NOT NULL DEFAULT 0 CHECK(cursor_revision BETWEEN 0 AND 640004),
 parent_count INTEGER NOT NULL CHECK(parent_count BETWEEN 1 AND 8194)
);
CREATE TABLE move_tree_retirement_parent(
 operation_id INTEGER NOT NULL REFERENCES move_tree_retirement(operation_id) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 160001),
 observation BLOB NOT NULL CHECK(typeof(observation)='blob' AND length(observation)=76),
 PRIMARY KEY(operation_id,ordinal)
) WITHOUT ROWID;
PRAGMA user_version=14;
