-- Shell tool calls an agent moved to the background, from its session's live updates.

CREATE TABLE IF NOT EXISTS session_background_tasks (
    session_id      TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    root_session_id TEXT NOT NULL REFERENCES sessions(id),
    tool_call_id    TEXT NOT NULL,
    title           TEXT,
    cwd             TEXT,
    started_at      TEXT NOT NULL,
    ended_at        TEXT,
    exit_code       INTEGER,
    state           TEXT NOT NULL CHECK (state IN ('running', 'exited', 'lost')),
    PRIMARY KEY (session_id, tool_call_id)
);

CREATE INDEX IF NOT EXISTS session_background_tasks_root_idx
    ON session_background_tasks (root_session_id);

CREATE INDEX IF NOT EXISTS session_background_tasks_state_idx
    ON session_background_tasks (state);
