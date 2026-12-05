CREATE TRIGGER entries_delete AFTER DELETE ON entries BEGIN
    INSERT INTO names(names, rowid, folded) VALUES ('delete', old.id, old.folded);
END;
