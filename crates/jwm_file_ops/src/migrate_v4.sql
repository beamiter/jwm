CREATE TABLE namespace_checkpoint(
    operation_id INTEGER NOT NULL REFERENCES operations(id) ON DELETE CASCADE,
    phase INTEGER NOT NULL CHECK(phase BETWEEN 0 AND 2),
    gate_revision INTEGER NOT NULL CHECK(gate_revision BETWEEN 1 AND 63),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 1 AND 4294967295),
    locator BLOB NOT NULL CHECK(typeof(locator)='blob' AND length(locator) BETWEEN 1 AND 4096),
    identity BLOB NOT NULL CHECK(typeof(identity)='blob' AND length(identity)=16),
    PRIMARY KEY(operation_id,phase)
);
PRAGMA user_version=4;
