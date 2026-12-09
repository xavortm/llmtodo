-- LLM-921: seen marks for each transcript file. See the SQLite migration
-- 0026_transcript_files.sql for the reasons.

CREATE TABLE transcript_file_seen (
    path           TEXT PRIMARY KEY,
    active_seconds BIGINT NOT NULL DEFAULT 0,
    owner_session  TEXT
);

CREATE TABLE transcript_file_usage_seen (
    path           TEXT NOT NULL,
    model          TEXT NOT NULL,
    requests       BIGINT NOT NULL DEFAULT 0,
    input          BIGINT NOT NULL DEFAULT 0,
    output         BIGINT NOT NULL DEFAULT 0,
    cache_write_5m BIGINT NOT NULL DEFAULT 0,
    cache_write_1h BIGINT NOT NULL DEFAULT 0,
    cache_read     BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (path, model)
);
