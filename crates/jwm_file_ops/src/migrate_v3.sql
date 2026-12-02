ALTER TABLE operations ADD COLUMN kind_variant INTEGER CHECK(
    kind_variant IS NULL OR
    (kind=6 AND kind_variant BETWEEN 8 AND 11) OR
    (kind=0 AND kind_variant BETWEEN 12 AND 15)
);
ALTER TABLE archived_legacy ADD COLUMN kind_variant INTEGER CHECK(
    kind_variant IS NULL OR
    (kind=6 AND kind_variant BETWEEN 8 AND 11) OR
    (kind=0 AND kind_variant BETWEEN 12 AND 15)
);
CREATE TABLE namespace_output(
    operation_id INTEGER PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
    name BLOB NOT NULL CHECK(typeof(name)='blob' AND length(name) BETWEEN 1 AND 255),
    identity BLOB NOT NULL CHECK(typeof(identity)='blob' AND length(identity)=16)
);
PRAGMA user_version=3;
