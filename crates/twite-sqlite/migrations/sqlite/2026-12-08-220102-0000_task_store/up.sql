-- Initial task store schema. Twite owns this table and its indexes;
-- application migrations are tracked separately from this migration.

-- One row per task. Timestamps are UTC microseconds since the Unix epoch, and
-- headers are JSON arrays of name and value bytes, so values that are not
-- UTF-8 survive. A task's request is kept until it completes, to run it again;
-- its bodies and result are NULL until it has them.
CREATE TABLE twite_tasks (
    id TEXT PRIMARY KEY NOT NULL,
    route TEXT NOT NULL,
    path TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    started_at BIGINT,
    finished_at BIGINT,
    retry_of TEXT,
    idempotency_key TEXT,
    fingerprint BLOB CHECK(length(fingerprint) = 32),
    request_method TEXT,
    request_uri TEXT,
    request_headers BLOB,
    request_body BLOB,
    result_status INTEGER,
    result_headers BLOB,
    result_body BLOB
);

-- An idempotency key names at most one task per route.
CREATE UNIQUE INDEX twite_tasks_idempotency
    ON twite_tasks (route, idempotency_key) WHERE idempotency_key IS NOT NULL;

-- Unfinished tasks are found by status, and finished ones expire by age.
CREATE INDEX twite_tasks_status ON twite_tasks (status);
CREATE INDEX twite_tasks_finished_at ON twite_tasks (finished_at);
