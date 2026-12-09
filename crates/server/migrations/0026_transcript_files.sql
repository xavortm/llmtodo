-- LLM-921: seen marks for each transcript file. A Claude Code subagent
-- shares its parent's session, and its transcript is one file in the
-- folder beside the parent's. With a mark per file, a subagent that
-- reports only its own file cannot take another agent's new time and
-- tokens.
--
-- transcript_usage_seen and transcript_time_seen keep one mark for a main
-- transcript and its subagent files together. They stay as they are. The
-- first write of such a transcript after the upgrade counts what is new
-- the old way, once, and then starts a mark for each file at what it holds.

-- How much of each file's cumulative active time is given to a ticket.
CREATE TABLE transcript_file_seen (
    path           TEXT PRIMARY KEY,
    active_seconds INTEGER NOT NULL DEFAULT 0,
    -- The subagent session that reports this file as its own. The main
    -- agent then no longer counts the file.
    owner_session  TEXT
) STRICT;

-- How much of each file's cumulative usage is given to a ticket.
CREATE TABLE transcript_file_usage_seen (
    path           TEXT NOT NULL,
    model          TEXT NOT NULL,
    requests       INTEGER NOT NULL DEFAULT 0,
    input          INTEGER NOT NULL DEFAULT 0,
    output         INTEGER NOT NULL DEFAULT 0,
    cache_write_5m INTEGER NOT NULL DEFAULT 0,
    cache_write_1h INTEGER NOT NULL DEFAULT 0,
    cache_read     INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (path, model)
) STRICT;
