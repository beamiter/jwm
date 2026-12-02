-- Only members admitted by the new guarded executor gain recovery authority.
-- Existing v22 attachments deliberately receive no protocol row.
CREATE TABLE rename_batch_member_protocol(
 operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
 synced_parent BLOB,
 synced_observation BLOB,
 CHECK((synced_parent IS NULL AND synced_observation IS NULL)
    OR (typeof(synced_parent)='blob' AND length(synced_parent)=16
        AND typeof(synced_observation)='blob' AND length(synced_observation)=76))
);
PRAGMA user_version=23;
