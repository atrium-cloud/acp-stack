//! Turns an agent starts with no client prompt, bracketed by `session_info_update`
//! `_meta.acpStack.agentTurn`. A row stands for a running one, from live updates only, until
//! the turn ends, a client prompt starts, or the agent process or the session goes away.

use super::*;

/// One live update's report on a session's own agent turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTurnChange {
    Running,
    Ended,
}

/// Which running agent turns [`end_agent_turns`] ends.
pub(super) enum EndedAgentTurns<'a> {
    /// Those of one target's sessions, or with `None` of every session.
    Target(Option<&'a str>),
    /// Those of the tree one root heads.
    Tree(&'a str),
    Session(&'a str),
}

/// End running agent turns inside the caller's transaction and bump the change of each
/// session that had one, returning those sessions.
pub(super) fn end_agent_turns(
    conn: &rusqlite::Connection,
    scope: EndedAgentTurns<'_>,
) -> Result<Vec<String>> {
    let (scope_sql, scope_id) = match scope {
        EndedAgentTurns::Target(target_id) => (
            "?1 IS NULL OR session_id IN (SELECT id FROM sessions WHERE target_id = ?1)",
            target_id,
        ),
        EndedAgentTurns::Tree(root_session_id) => (
            "session_id = ?1 OR session_id IN \
             (SELECT session_id FROM session_subagents WHERE root_session_id = ?1)",
            Some(root_session_id),
        ),
        EndedAgentTurns::Session(session_id) => ("session_id = ?1", Some(session_id)),
    };
    let mut statement = conn.prepare(&format!(
        "DELETE FROM session_agent_turns WHERE {scope_sql} RETURNING session_id"
    ))?;
    let session_ids = statement
        .query_map(params![scope_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for session_id in &session_ids {
        bump_session_change(conn, session_id)?;
    }
    Ok(session_ids)
}

impl StateStore {
    /// Apply one live update's agent-turn report to `session_id`, skipping one from a tree in
    /// `replaying_roots`. Returns whether the session's turn changed.
    pub fn record_agent_turn(
        &self,
        session_id: &str,
        change: AgentTurnChange,
        replaying_roots: &[String],
    ) -> Result<bool> {
        let now = current_timestamp();
        let changed = self.persist_many_with_outbox("sessions", &now, |conn| {
            let root_session_id = super::subagents::root_session_of(conn, session_id)?;
            if replaying_roots.contains(&root_session_id) {
                return Ok(Vec::new());
            }
            match change {
                AgentTurnChange::Ended => {
                    end_agent_turns(conn, EndedAgentTurns::Session(session_id))
                }
                AgentTurnChange::Running => {
                    let inserted = conn.execute(
                        "INSERT INTO session_agent_turns (session_id, started_at) VALUES (?1, ?2) \
                         ON CONFLICT (session_id) DO NOTHING",
                        params![session_id, now],
                    )?;
                    if inserted == 0 {
                        return Ok(Vec::new());
                    }
                    bump_session_change(conn, session_id)?;
                    Ok(vec![session_id.to_owned()])
                }
            }
        })?;
        Ok(!changed.is_empty())
    }

    /// End the running agent turns of the tree `root_session_id` heads, as its session closes
    /// or detaches.
    pub fn end_tree_agent_turns(&self, root_session_id: &str) -> Result<Vec<String>> {
        let now = current_timestamp();
        self.persist_many_with_outbox("sessions", &now, |conn| {
            end_agent_turns(conn, EndedAgentTurns::Tree(root_session_id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with_session(dir: &tempfile::TempDir) -> StateStore {
        let store = StateStore::open(dir.path().join("state.sqlite")).expect("open state");
        store.migrate().expect("migrate");
        let record = NewSessionRecord {
            id: "sess_root".to_owned(),
            agent_id: "target_a".to_owned(),
            cwd: "/work".to_owned(),
            title: None,
            metadata_json: "{}".to_owned(),
        };
        store
            .insert_session_for_target("target_a", "agent_root".to_owned(), record)
            .expect("session inserted");
        store
    }

    fn turn(store: &StateStore, change: AgentTurnChange, replaying: &[String]) -> bool {
        store
            .record_agent_turn("sess_root", change, replaying)
            .expect("turn recorded")
    }

    fn running_turns(store: &StateStore) -> u64 {
        store.running_work(None).expect("running work").agent_turns
    }

    #[test]
    fn an_agent_turn_runs_until_it_ends_or_a_client_prompt_starts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_with_session(&dir);
        assert!(!turn(
            &store,
            AgentTurnChange::Running,
            &["sess_root".to_owned()]
        ));
        assert_eq!(running_turns(&store), 0);

        assert!(turn(&store, AgentTurnChange::Running, &[]));
        assert_eq!(running_turns(&store), 1);
        assert!(turn(&store, AgentTurnChange::Ended, &[]));
        assert_eq!(running_turns(&store), 0);

        turn(&store, AgentTurnChange::Running, &[]);
        let prompt = NewPromptRecord {
            id: next_prompt_id(),
            session_id: "sess_root".to_owned(),
            prompt_json: "[]".to_owned(),
        };
        store.insert_prompt(prompt).expect("prompt");
        assert_eq!(running_turns(&store), 0);

        turn(&store, AgentTurnChange::Running, &[]);
        store.reconcile_orphaned_sessions(None).expect("reconcile");
        assert_eq!(running_turns(&store), 0);
    }
}
