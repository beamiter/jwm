-- Strict allowlist. Any application or third-party trigger change needs a
-- fresh review before bypassing the per-row FTS delete. sqlite_schema omits
-- IF NOT EXISTS and the last semicolon. No database SQL is ever executed.
SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='index'
              AND sql='CREATE INDEX tracks_by_root ON tracks(root_id)')
   AND EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table'
              AND sql='CREATE VIRTUAL TABLE search USING fts5(title,artist,album,path,content=''tracks'',content_rowid=''id'')')
   AND NOT EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')
   AND (SELECT count(*) FROM main.sqlite_schema WHERE type='trigger')=4
   AND (SELECT count(*) FROM main.sqlite_schema WHERE type='trigger' AND sql IN (
       ?1,
       'CREATE TRIGGER tracks_ai AFTER INSERT ON tracks BEGIN
INSERT INTO search(rowid,title,artist,album,path) VALUES(new.id,new.title,new.artist,new.album,new.path); END',
       'CREATE TRIGGER tracks_au AFTER UPDATE ON tracks
WHEN old.id IS NOT new.id OR old.title IS NOT new.title OR old.artist IS NOT new.artist
OR old.album IS NOT new.album OR old.path IS NOT new.path BEGIN
INSERT INTO search(search,rowid,title,artist,album,path) VALUES(''delete'',old.id,old.title,old.artist,old.album,old.path);
INSERT INTO search(rowid,title,artist,album,path) VALUES(new.id,new.title,new.artist,new.album,new.path); END',
       'CREATE TRIGGER jwm_music_playback_cursor AFTER UPDATE OF cursor ON queue_state BEGIN
                    SELECT CASE WHEN (SELECT epoch FROM queue_session WHERE singleton=1)>=9223372036854775807 THEN RAISE(ABORT,''Queue session limit reached'') END;
                    UPDATE queue_session SET epoch=epoch+1 WHERE singleton=1;
                    DELETE FROM queue_playback;
                END'
   ))=4
