-- Agent-side deletes of locally deleted sessions that the owning Agent has not
-- confirmed yet; a list sync of that Agent sends them and skips their sessions.

CREATE TABLE IF NOT EXISTS session_pending_deletes (
    agent_id         text NOT NULL,
    agent_session_id text NOT NULL,
    attempts         integer NOT NULL DEFAULT 0,
    created_at       timestamptz NOT NULL,
    PRIMARY KEY (agent_id, agent_session_id)
);

ALTER TABLE session_pending_deletes ENABLE ROW LEVEL SECURITY;
REVOKE ALL ON TABLE session_pending_deletes FROM PUBLIC;

DO $$
DECLARE
    api_role_name text;
BEGIN
    FOREACH api_role_name IN ARRAY ARRAY['anon', 'authenticated'] LOOP
        IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = api_role_name) THEN
            EXECUTE format('REVOKE ALL ON TABLE session_pending_deletes FROM %I', api_role_name);
        END IF;
    END LOOP;
END $$;
