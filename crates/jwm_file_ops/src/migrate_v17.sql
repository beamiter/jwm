ALTER TABLE tree_copy_stage ADD COLUMN hard_links INTEGER NOT NULL DEFAULT 0 CHECK(hard_links IN (0,1));
ALTER TABLE move_tree_retirement ADD COLUMN link_count INTEGER NOT NULL DEFAULT 0 CHECK(link_count BETWEEN 0 AND 160000);
CREATE TABLE move_tree_retirement_link(
 operation_id INTEGER NOT NULL REFERENCES move_tree_retirement(operation_id) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 159999),
 removed INTEGER NOT NULL CHECK(removed BETWEEN 0 AND 160000),
 observation BLOB CHECK(observation IS NULL OR (typeof(observation)='blob' AND length(observation)=76)),
 PRIMARY KEY(operation_id,ordinal)
) WITHOUT ROWID;
PRAGMA user_version=17;
