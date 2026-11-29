-- Agent-side deletes of locally deleted sessions that the owning Agent has not
-- confirmed yet; a list sync of that Agent sends them and skips their sessions.

CREATE TABLE IF NOT EXISTS session_pending_deletes (
    agent_id         TEXT NOT NULL,
    agent_session_id TEXT NOT NULL,
    attempts         INTEGER NOT NULL DEFAULT 0,
    created_at       TEXT NOT NULL,
    PRIMARY KEY (agent_id, agent_session_id)
);
