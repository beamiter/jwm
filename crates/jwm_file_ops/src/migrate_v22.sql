CREATE TABLE rename_batch_roots(
 root_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
 members INTEGER NOT NULL CHECK(members BETWEEN 1 AND 4096)
);
CREATE TABLE rename_batch_members(
 root_id INTEGER NOT NULL REFERENCES rename_batch_roots(root_id) ON DELETE CASCADE,
 ordinal INTEGER NOT NULL CHECK(ordinal>=0),
 target BLOB NOT NULL CHECK(typeof(target)='blob' AND length(target) BETWEEN 1 AND 255),
 dependency INTEGER CHECK(dependency IS NULL OR (dependency>=0 AND dependency<ordinal)),
 operation_id INTEGER UNIQUE REFERENCES operations(id) ON DELETE RESTRICT,
 PRIMARY KEY(root_id,ordinal)
);
CREATE TABLE rename_batch_prune(root_id INTEGER PRIMARY KEY);
CREATE TRIGGER rename_batch_plan_immutable BEFORE UPDATE ON rename_batch_members
WHEN NEW.root_id!=OLD.root_id OR NEW.ordinal!=OLD.ordinal OR NEW.target!=OLD.target
 OR NEW.dependency IS NOT OLD.dependency OR OLD.operation_id IS NOT NULL
BEGIN SELECT RAISE(ABORT,'immutable rename batch plan'); END;
CREATE TRIGGER rename_batch_root_immutable BEFORE UPDATE ON rename_batch_roots
BEGIN SELECT RAISE(ABORT,'immutable rename batch root'); END;
CREATE TRIGGER keep_rename_batch BEFORE DELETE ON operations
WHEN (EXISTS(SELECT 1 FROM rename_batch_roots r WHERE r.root_id=OLD.id AND NOT EXISTS(SELECT 1 FROM rename_batch_prune WHERE root_id=r.root_id))
 OR EXISTS(SELECT 1 FROM rename_batch_members m WHERE m.operation_id=OLD.id AND NOT EXISTS(SELECT 1 FROM rename_batch_prune WHERE root_id=m.root_id)))
BEGIN SELECT RAISE(ABORT,'retention cannot split a rename batch'); END;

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
   AND NOT EXISTS(SELECT 1 FROM namespace_reversal_link WHERE operation_id=NEW.id);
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
 UPDATE recent_reversal_control SET legacy_boundary=1 WHERE singleton=1
   AND (SELECT count(*) FROM recent_reversal_roots)>64;
 DELETE FROM recent_reversal_roots WHERE root_id IN
   (SELECT root_id FROM recent_reversal_roots ORDER BY forward_sequence DESC LIMIT -1 OFFSET 64);
END;

PRAGMA user_version=22;
