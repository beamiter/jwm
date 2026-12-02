CREATE TABLE operations(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    request_key BLOB NOT NULL UNIQUE CHECK(typeof(request_key)='blob' AND length(request_key)=16),
    kind INTEGER NOT NULL CHECK(kind BETWEEN 0 AND 7),
    state INTEGER NOT NULL CHECK(state BETWEEN 0 AND 7),
    revision INTEGER NOT NULL CHECK(revision BETWEEN 0 AND 63),
    effect INTEGER NOT NULL CHECK(effect BETWEEN 0 AND 2),
    cancellation INTEGER CHECK(cancellation BETWEEN 0 AND 1),
    detail TEXT NOT NULL CHECK(length(CAST(detail AS BLOB))<=2048),
    destination_path BLOB CHECK(destination_path IS NULL OR (typeof(destination_path)='blob' AND length(destination_path) BETWEEN 1 AND 4096)),
    destination_identity BLOB CHECK(destination_identity IS NULL OR (typeof(destination_identity)='blob' AND length(destination_identity)=16)),
    destination_name BLOB CHECK(destination_name IS NULL OR (typeof(destination_name)='blob' AND length(destination_name) BETWEEN 1 AND 255)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK((destination_path IS NULL)=(destination_identity IS NULL)),
    CHECK(destination_name IS NULL OR destination_path IS NOT NULL)
);
CREATE TABLE sources(
    operation_id INTEGER NOT NULL REFERENCES operations(id),
    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 127),
    path BLOB NOT NULL CHECK(typeof(path)='blob' AND length(path) BETWEEN 1 AND 4096),
    identity BLOB NOT NULL CHECK(typeof(identity)='blob' AND length(identity)=16),
    PRIMARY KEY(operation_id,ordinal)
);
CREATE TABLE events(
    operation_id INTEGER NOT NULL REFERENCES operations(id),
    revision INTEGER NOT NULL CHECK(revision BETWEEN 0 AND 63),
    state INTEGER NOT NULL CHECK(state BETWEEN 0 AND 7),
    effect INTEGER NOT NULL CHECK(effect BETWEEN 0 AND 2),
    cancellation INTEGER CHECK(cancellation BETWEEN 0 AND 1),
    detail TEXT NOT NULL CHECK(length(CAST(detail AS BLOB))<=2048),
    recorded_at INTEGER NOT NULL,
    PRIMARY KEY(operation_id,revision)
);
PRAGMA application_id=1246121808;
PRAGMA user_version=1;
