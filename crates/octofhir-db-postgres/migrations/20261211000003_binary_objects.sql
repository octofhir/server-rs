CREATE TABLE binary_objects (
    binary_id text NOT NULL,
    version_id text NOT NULL,
    provider text NOT NULL,
    bucket text NOT NULL,
    object_key text NOT NULL,
    size bigint NOT NULL CHECK (size >= 0),
    etag text,
    PRIMARY KEY (binary_id, version_id),
    UNIQUE (provider, bucket, object_key)
);
