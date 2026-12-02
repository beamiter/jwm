ALTER TABLE operations ADD COLUMN issued_sequence INTEGER CHECK(issued_sequence IS NULL OR issued_sequence>0);
CREATE UNIQUE INDEX operations_issued_sequence ON operations(issued_sequence) WHERE issued_sequence IS NOT NULL;
CREATE TABLE request_epoch(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    epoch BLOB NOT NULL CHECK(typeof(epoch)='blob' AND length(epoch)=8),
    issued INTEGER NOT NULL CHECK(issued>=0),
    expired_through INTEGER NOT NULL CHECK(expired_through BETWEEN 0 AND issued)
);
INSERT INTO request_epoch VALUES(1,randomblob(8),0,0);
CREATE TABLE archived_legacy(
    operation_id INTEGER PRIMARY KEY CHECK(operation_id>0),
    request_key BLOB NOT NULL UNIQUE CHECK(typeof(request_key)='blob' AND length(request_key)=16),
    kind INTEGER NOT NULL CHECK(kind BETWEEN 0 AND 7),
    state INTEGER NOT NULL CHECK(state IN (4,5,6)),
    finished_at INTEGER NOT NULL
);
CREATE TABLE copy_publication(
    operation_id INTEGER PRIMARY KEY REFERENCES operations(id),
    gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 1 AND 63),
    staged_identity BLOB NOT NULL CHECK(typeof(staged_identity)='blob' AND length(staged_identity)=16),
    observation BLOB CHECK(observation IS NULL OR (typeof(observation)='blob' AND length(observation)=56))
);
PRAGMA user_version=2;
