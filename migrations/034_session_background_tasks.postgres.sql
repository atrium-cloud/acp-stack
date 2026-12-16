-- Shell tool calls an agent moved to the background, from its session's live updates.

CREATE TABLE IF NOT EXISTS session_background_tasks (
    session_id      text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    root_session_id text NOT NULL REFERENCES sessions(id),
    tool_call_id    text NOT NULL,
    title           text,
    cwd             text,
    started_at      timestamptz NOT NULL,
    ended_at        timestamptz,
    exit_code       integer,
    state           text NOT NULL CHECK (state IN ('running', 'exited', 'lost')),
    PRIMARY KEY (session_id, tool_call_id)
);

ALTER TABLE session_background_tasks ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON TABLE session_background_tasks FROM PUBLIC;

DO $$
DECLARE
    api_role_name text;
BEGIN
    FOREACH api_role_name IN ARRAY ARRAY['anon', 'authenticated'] LOOP
        IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = api_role_name) THEN
            EXECUTE format('REVOKE ALL ON TABLE session_background_tasks FROM %I', api_role_name);
        END IF;
    END LOOP;
END $$;

CREATE INDEX IF NOT EXISTS session_background_tasks_root_idx
    ON session_background_tasks (root_session_id);

CREATE INDEX IF NOT EXISTS session_background_tasks_state_idx
    ON session_background_tasks (state);
