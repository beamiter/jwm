CREATE TABLE rename_batch_inverse_roots(
 attempt_id INTEGER PRIMARY KEY REFERENCES rename_batch_roots(root_id) ON DELETE CASCADE,
 original_root INTEGER NOT NULL REFERENCES rename_batch_roots(root_id) ON DELETE RESTRICT,
 generation INTEGER NOT NULL CHECK(typeof(generation)='integer' AND generation BETWEEN 1 AND 4294967295),
 direction INTEGER NOT NULL CHECK(direction IN(0,1)),
 CHECK(attempt_id!=original_root)
);
CREATE INDEX rename_batch_inverse_generation ON rename_batch_inverse_roots(original_root,generation);
CREATE TABLE rename_batch_inverse_slots(
 attempt_id INTEGER NOT NULL REFERENCES rename_batch_inverse_roots(attempt_id) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL CHECK(ordinal>=0),
 original_ordinal INTEGER NOT NULL CHECK(original_ordinal>=0),
 PRIMARY KEY(attempt_id,ordinal),
 UNIQUE(attempt_id,original_ordinal),
 FOREIGN KEY(attempt_id,ordinal) REFERENCES rename_batch_members(root_id,ordinal) ON DELETE CASCADE
);
CREATE TABLE rename_batch_legacy_inverses(
 root_id INTEGER PRIMARY KEY REFERENCES rename_batch_roots(root_id) ON DELETE CASCADE
);
CREATE VIEW rename_batch_family AS
 SELECT r.root_id,coalesce(i.original_root,r.root_id) AS original_root
 FROM rename_batch_roots r LEFT JOIN rename_batch_inverse_roots i ON i.attempt_id=r.root_id;
CREATE TRIGGER rename_batch_inverse_root_immutable BEFORE UPDATE ON rename_batch_inverse_roots
BEGIN SELECT RAISE(ABORT,'immutable inverse root'); END;
CREATE TRIGGER rename_batch_inverse_slot_immutable BEFORE UPDATE ON rename_batch_inverse_slots
BEGIN SELECT RAISE(ABORT,'immutable inverse slot'); END;
CREATE TRIGGER rename_batch_inverse_logical_root BEFORE INSERT ON rename_batch_inverse_roots
WHEN EXISTS(SELECT 1 FROM rename_batch_inverse_roots WHERE attempt_id=NEW.original_root)
BEGIN SELECT RAISE(ABORT,'inverse requires logical root'); END;
-- An older retention writer grants one root's permit only. It must never split
-- a family that the new grouped inverse protocol has connected.
CREATE TRIGGER keep_rename_batch_family BEFORE DELETE ON rename_batch_roots
WHEN EXISTS(SELECT 1 FROM rename_batch_family f WHERE f.original_root=(
 SELECT original_root FROM rename_batch_family WHERE root_id=OLD.root_id)
 AND NOT EXISTS(SELECT 1 FROM rename_batch_prune p WHERE p.root_id=f.root_id))
BEGIN SELECT RAISE(ABORT,'retention cannot split inverse family'); END;
INSERT INTO rename_batch_legacy_inverses(root_id)
 SELECT DISTINCT m.root_id FROM rename_batch_members m JOIN namespace_reversal_link l ON l.root_id=m.operation_id;
-- Whichever admission wins first seals the family against the other mode.
-- This also fences a cached v23 writer that cannot see the new Rust gate.
CREATE TRIGGER guard_rename_batch_leaf_inverse BEFORE INSERT ON namespace_reversal_link
WHEN EXISTS(
 SELECT 1 FROM rename_batch_members m JOIN rename_batch_family f ON f.root_id=m.root_id
 JOIN rename_batch_inverse_roots i ON i.original_root=f.original_root
 WHERE m.operation_id=NEW.root_id
)
BEGIN SELECT RAISE(ABORT,'grouped inverse already owns rename family'); END;
CREATE TRIGGER mark_rename_batch_legacy_inverse AFTER INSERT ON namespace_reversal_link
BEGIN
 INSERT OR IGNORE INTO rename_batch_legacy_inverses(root_id)
 SELECT f.original_root FROM rename_batch_members m JOIN rename_batch_family f ON f.root_id=m.root_id
 WHERE m.operation_id=NEW.root_id;
END;

DROP TRIGGER recent_reversal_completed;
CREATE TRIGGER recent_reversal_completed AFTER UPDATE OF state,effect ON operations
WHEN NEW.state=4 AND NEW.effect=2 AND NOT(OLD.state=4 AND OLD.effect=2)
 AND NOT EXISTS(SELECT 1 FROM rename_batch_members WHERE operation_id=NEW.id)
BEGIN
 UPDATE recent_reversal_control SET sequence=sequence+1 WHERE singleton=1;
 -- Every confirmed forward mutation invalidates redo, including old open writers.
 UPDATE recent_reversal_roots SET redo_eligible=0
 WHERE redo_eligible=1 AND (NOT EXISTS(SELECT 1 FROM namespace_reversal_link WHERE operation_id=NEW.id)
    OR NOT EXISTS(SELECT 1 FROM recent_reversal_admission WHERE operation_id=NEW.id AND recent_sequence IS NOT NULL));
 UPDATE recent_reversal_control SET forward_sequence=sequence
 WHERE singleton=1 AND (NOT EXISTS(SELECT 1 FROM namespace_reversal_link WHERE operation_id=NEW.id)
    OR (NOT EXISTS(SELECT 1 FROM recent_reversal_admission WHERE operation_id=NEW.id AND recent_sequence IS NOT NULL)
        AND NOT EXISTS(SELECT 1 FROM recent_reversal_roots WHERE root_id=(SELECT root_id FROM namespace_reversal_link WHERE operation_id=NEW.id))));
 -- Selective/manual history changes are an explicit global shortcut boundary.
 UPDATE recent_reversal_control SET opaque_sequence=sequence
 WHERE singleton=1 AND EXISTS(SELECT 1 FROM namespace_reversal_link WHERE operation_id=NEW.id)
    AND NOT EXISTS(SELECT 1 FROM recent_reversal_roots WHERE root_id=(SELECT root_id FROM namespace_reversal_link WHERE operation_id=NEW.id));
 INSERT INTO recent_reversal_roots(root_id,forward_sequence,head_id,head_sequence,undone,supported,redo_eligible)
 SELECT NEW.id,sequence,NEW.id,sequence,0,
   EXISTS(SELECT 1 FROM recent_reversal_admission WHERE operation_id=NEW.id AND single_root=1)
   AND NEW.kind IN(1,5) AND NEW.lease_identity IS NOT NULL AND NEW.recovery_resolution IS NULL
   AND EXISTS(SELECT 1 FROM namespace_reversal_proof WHERE operation_id=NEW.id),0
 FROM recent_reversal_control WHERE singleton=1
   AND NOT EXISTS(SELECT 1 FROM namespace_reversal_link WHERE operation_id=NEW.id)
   AND NOT EXISTS(SELECT 1 FROM rename_batch_inverse_roots WHERE attempt_id=NEW.id);
 UPDATE recent_reversal_roots SET
   supported=supported AND head_id=(SELECT previous_id FROM namespace_reversal_link WHERE operation_id=NEW.id),
   head_id=NEW.id,
   head_sequence=(SELECT sequence FROM recent_reversal_control WHERE singleton=1),
   undone=(SELECT direction=0 FROM namespace_reversal_link WHERE operation_id=NEW.id),
   redo_eligible=(SELECT direction=0 FROM namespace_reversal_link WHERE operation_id=NEW.id)
      AND EXISTS(SELECT 1 FROM recent_reversal_admission a,recent_reversal_control c
                 WHERE a.operation_id=NEW.id
                 AND a.forward_sequence=c.forward_sequence AND c.singleton=1)
 WHERE root_id=(SELECT root_id FROM namespace_reversal_link WHERE operation_id=NEW.id);
 UPDATE recent_reversal_control SET opaque_sequence=sequence WHERE singleton=1
   AND EXISTS(SELECT 1 FROM rename_batch_inverse_roots WHERE attempt_id=NEW.id);
 UPDATE recent_reversal_control SET legacy_boundary=1 WHERE singleton=1
   AND (SELECT count(*) FROM recent_reversal_roots)>64;
 DELETE FROM recent_reversal_roots WHERE root_id IN
   (SELECT root_id FROM recent_reversal_roots ORDER BY forward_sequence DESC LIMIT -1 OFFSET 64);
END;


PRAGMA user_version=24;
