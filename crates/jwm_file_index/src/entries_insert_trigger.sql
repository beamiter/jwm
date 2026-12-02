CREATE TRIGGER entries_insert AFTER INSERT ON entries BEGIN
    INSERT INTO names(rowid, folded) VALUES (new.id, new.folded);
END;
