CREATE TABLE recent_reversal_control(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1),
 sequence INTEGER NOT NULL CHECK(typeof(sequence)='integer' AND sequence>=0),
 forward_sequence INTEGER NOT NULL CHECK(forward_sequence>=0),
 opaque_sequence INTEGER NOT NULL CHECK(opaque_sequence>=0),
 legacy_boundary INTEGER NOT NULL CHECK(legacy_boundary IN(0,1))
);
INSERT INTO recent_reversal_control VALUES(1,0,0,0,EXISTS(SELECT 1 FROM operations WHERE effect IN(1,2)));
CREATE TABLE recent_reversal_admission(
 operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
 single_root INTEGER NOT NULL CHECK(single_root IN(0,1)),
 forward_sequence INTEGER NOT NULL CHECK(forward_sequence>=0),
 recent_sequence INTEGER CHECK(recent_sequence IS NULL OR recent_sequence>=0)
);
-- No FK: pruning an operation expires its shortcut instead of exposing an older root.
CREATE TABLE recent_reversal_roots(
 root_id INTEGER PRIMARY KEY,
 forward_sequence INTEGER NOT NULL UNIQUE CHECK(forward_sequence>0),
 head_id INTEGER NOT NULL,
 head_sequence INTEGER NOT NULL CHECK(head_sequence>0),
 undone INTEGER NOT NULL CHECK(undone IN(0,1)),
 supported INTEGER NOT NULL CHECK(supported IN(0,1)),
 redo_eligible INTEGER NOT NULL CHECK(redo_eligible IN(0,1))
);
CREATE TRIGGER recent_reversal_completed AFTER UPDATE OF state,effect ON operations
WHEN NEW.state=4 AND NEW.effect=2 AND NOT(OLD.state=4 AND OLD.effect=2)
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
PRAGMA user_version=20;
