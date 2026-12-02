ALTER TABLE operations ADD COLUMN lease_identity BLOB CHECK(
    lease_identity IS NULL OR (typeof(lease_identity)='blob' AND length(lease_identity)=16)
);
ALTER TABLE operations ADD COLUMN recovery_resolution INTEGER CHECK(recovery_resolution IN (0,1));
CREATE TABLE move_hold_binding(
    operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
    original_parent BLOB NOT NULL CHECK(typeof(original_parent)='blob' AND length(original_parent)=16),
    hold_parent BLOB NOT NULL CHECK(typeof(hold_parent)='blob' AND length(hold_parent)=16),
    deletion_started INTEGER NOT NULL DEFAULT 0 CHECK(deletion_started IN (0,1))
);
PRAGMA user_version=5;
