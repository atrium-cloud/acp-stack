-- Turns an agent started on its own, with no client prompt, that are still running.

CREATE TABLE IF NOT EXISTS session_agent_turns (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    started_at TEXT NOT NULL
);
