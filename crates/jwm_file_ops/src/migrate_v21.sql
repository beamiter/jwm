CREATE TABLE copy_undo_proof(
 operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
 observation BLOB NOT NULL CHECK(typeof(observation)='blob' AND length(observation)=76),
 digest BLOB NOT NULL CHECK(typeof(digest)='blob' AND length(digest)=32),
 vault_identity BLOB NOT NULL CHECK(typeof(vault_identity)='blob' AND length(vault_identity)=16)
);

CREATE TRIGGER recent_copy_undo_supported AFTER INSERT ON recent_reversal_roots
WHEN NEW.supported=0 AND EXISTS(
 SELECT 1 FROM copy_undo_proof p JOIN operations o ON o.id=p.operation_id
 JOIN recent_reversal_admission a ON a.operation_id=o.id
 WHERE o.id=NEW.root_id AND o.kind=0 AND o.kind_variant IS NULL
 AND o.lease_identity IS NOT NULL AND o.recovery_resolution IS NULL AND a.single_root=1
)
BEGIN
 UPDATE recent_reversal_roots SET supported=1 WHERE root_id=NEW.root_id;
END;

-- Held data keeps its root and latest Undo even after shortcut expiry.
CREATE VIEW held_copy_undo AS
 SELECT p.operation_id AS root_id, head.operation_id AS head_id
 FROM copy_undo_proof p JOIN namespace_reversal_link head ON head.operation_id=(
   SELECT l.operation_id FROM namespace_reversal_link l JOIN operations o ON o.id=l.operation_id
   WHERE l.root_id=p.operation_id AND o.state=4 AND o.effect=2
   ORDER BY l.operation_id DESC LIMIT 1
 ) WHERE head.direction=0;

-- Older open writers do not yet know to omit these rows during retention.
CREATE TRIGGER keep_held_copy_undo BEFORE DELETE ON operations
WHEN EXISTS(SELECT 1 FROM held_copy_undo WHERE OLD.id IN (root_id,head_id))
BEGIN
 SELECT RAISE(ABORT,'retention cannot forget a held copied file');
END;

PRAGMA user_version=21;
