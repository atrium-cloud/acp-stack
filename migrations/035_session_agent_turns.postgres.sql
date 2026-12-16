-- Turns an agent started on its own, with no client prompt, that are still running.

CREATE TABLE IF NOT EXISTS session_agent_turns (
    session_id text PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    started_at timestamptz NOT NULL
);

ALTER TABLE session_agent_turns ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON TABLE session_agent_turns FROM PUBLIC;

DO $$
DECLARE
    api_role_name text;
BEGIN
    FOREACH api_role_name IN ARRAY ARRAY['anon', 'authenticated'] LOOP
        IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = api_role_name) THEN
            EXECUTE format('REVOKE ALL ON TABLE session_agent_turns FROM %I', api_role_name);
        END IF;
    END LOOP;
END $$;
