//! Shell tool calls an agent moved to the background, from live updates only: a replay never
//! inserts or reopens a row. A row ends `exited`, or `lost` with its agent process or session.

use std::collections::HashMap;

use super::*;

/// Most background tasks one session response carries, newest first.
const MAX_SESSION_BACKGROUND_TASKS: u32 = 50;

pub(super) const BACKGROUND_TASK_STATE_RUNNING: &str = "running";
const BACKGROUND_TASK_STATE_EXITED: &str = "exited";
const BACKGROUND_TASK_STATE_LOST: &str = "lost";

const BACKGROUND_TASK_COLUMNS: &str =
    "session_id, tool_call_id, title, cwd, state, exit_code, started_at, ended_at";

/// One live update's effect on a session's background tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundTaskChange {
    /// The call ended with its process moved to the background.
    Started {
        tool_call_id: String,
        title: Option<String>,
        cwd: Option<String>,
    },
    /// A background process exited; `None` is a kill or an unknown exit.
    Exited {
        tool_call_id: String,
        exit_code: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTaskRecord {
    pub session_id: String,
    pub tool_call_id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub state: String,
    pub exit_code: Option<i64>,
    pub started_at: String,
    pub ended_at: Option<String>,
}

fn row_to_background_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<BackgroundTaskRecord> {
    Ok(BackgroundTaskRecord {
        session_id: row.get(0)?,
        tool_call_id: row.get(1)?,
        title: row.get(2)?,
        cwd: row.get(3)?,
        state: row.get(4)?,
        exit_code: row.get(5)?,
        started_at: row.get(6)?,
        ended_at: row.get(7)?,
    })
}

/// Which running background tasks [`lose_background_tasks`] ends.
pub(super) enum LostBackgroundTasks<'a> {
    /// Those of one target's sessions, or with `None` of every session.
    Target(Option<&'a str>),
    /// Those of the tree one root heads.
    Tree(&'a str),
}

/// Mark running background tasks `lost` inside the caller's transaction and bump the
/// change of each session that held one, returning those sessions.
pub(super) fn lose_background_tasks(
    conn: &rusqlite::Connection,
    scope: LostBackgroundTasks<'_>,
    now: &str,
) -> Result<Vec<String>> {
    let (scope_sql, scope_id) = match scope {
        LostBackgroundTasks::Target(target_id) => (
            "(?3 IS NULL OR session_id IN (SELECT id FROM sessions WHERE target_id = ?3))",
            target_id,
        ),
        LostBackgroundTasks::Tree(root_session_id) => {
            ("root_session_id = ?3", Some(root_session_id))
        }
    };
    let mut statement = conn.prepare(&format!(
        "UPDATE session_background_tasks SET state = ?1, ended_at = ?2 \
         WHERE state = ?4 AND {scope_sql} RETURNING session_id"
    ))?;
    let lost = params![
        BACKGROUND_TASK_STATE_LOST,
        now,
        scope_id,
        BACKGROUND_TASK_STATE_RUNNING
    ];
    let mut session_ids = statement
        .query_map(lost, |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    session_ids.sort();
    session_ids.dedup();
    for session_id in &session_ids {
        bump_session_change(conn, session_id)?;
    }
    Ok(session_ids)
}

impl StateStore {
    /// Apply one live update's change to `session_id`'s background tasks, skipping one from a
    /// tree in `replaying_roots`, a start for a call that has a row, and an exit for one not
    /// running. Returns whether a row changed.
    pub fn record_background_task_change(
        &self,
        session_id: &str,
        change: &BackgroundTaskChange,
        replaying_roots: &[String],
    ) -> Result<bool> {
        let now = current_timestamp();
        let changed = self.persist_many_with_outbox("sessions", &now, |conn| {
            let root_session_id: String = conn.query_row(
                "SELECT COALESCE( \
                     (SELECT root_session_id FROM session_subagents WHERE session_id = ?1), ?1)",
                params![session_id],
                |row| row.get(0),
            )?;
            if replaying_roots.contains(&root_session_id) {
                return Ok(Vec::new());
            }
            let affected = match change {
                BackgroundTaskChange::Started {
                    tool_call_id,
                    title,
                    cwd,
                } => conn.execute(
                    r#"
                    INSERT INTO session_background_tasks
                        (session_id, root_session_id, tool_call_id, title, cwd, started_at, state)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                    ON CONFLICT (session_id, tool_call_id) DO NOTHING
                    "#,
                    params![
                        session_id,
                        root_session_id,
                        tool_call_id,
                        title,
                        cwd,
                        now,
                        BACKGROUND_TASK_STATE_RUNNING
                    ],
                )?,
                BackgroundTaskChange::Exited {
                    tool_call_id,
                    exit_code,
                } => conn.execute(
                    r#"
                    UPDATE session_background_tasks
                    SET state = ?1, exit_code = ?2, ended_at = ?3
                    WHERE session_id = ?4 AND tool_call_id = ?5 AND state = ?6
                    "#,
                    params![
                        BACKGROUND_TASK_STATE_EXITED,
                        exit_code,
                        now,
                        session_id,
                        tool_call_id,
                        BACKGROUND_TASK_STATE_RUNNING
                    ],
                )?,
            };
            if affected == 0 {
                return Ok(Vec::new());
            }
            bump_session_change(conn, session_id)?;
            Ok(vec![session_id.to_owned()])
        })?;
        Ok(!changed.is_empty())
    }

    /// The background tasks of each of `session_ids` that has any, newest first and at most
    /// [`MAX_SESSION_BACKGROUND_TASKS`] per session.
    pub fn background_tasks_of(
        &self,
        session_ids: &[&str],
    ) -> Result<HashMap<String, Vec<BackgroundTaskRecord>>> {
        if session_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = vec!["?"; session_ids.len()].join(", ");
        let mut statement = self.connection().prepare(&format!(
            r#"
            SELECT {BACKGROUND_TASK_COLUMNS}
            FROM (
                SELECT {BACKGROUND_TASK_COLUMNS},
                       ROW_NUMBER() OVER (
                           PARTITION BY session_id
                           ORDER BY started_at DESC, tool_call_id DESC
                       ) AS row_number
                FROM session_background_tasks
                WHERE session_id IN ({placeholders})
            )
            WHERE row_number <= {MAX_SESSION_BACKGROUND_TASKS}
            ORDER BY session_id, started_at DESC, tool_call_id DESC
            "#
        ))?;
        let mut tasks: HashMap<String, Vec<BackgroundTaskRecord>> = HashMap::new();
        let rows = statement.query_map(
            rusqlite::params_from_iter(session_ids),
            row_to_background_task,
        )?;
        for task in rows {
            let task = task?;
            tasks.entry(task.session_id.clone()).or_default().push(task);
        }
        Ok(tasks)
    }

    /// Mark the running background tasks of the tree `root_session_id` heads `lost`, as its
    /// session closes or detaches: the agent stops the session's processes with it.
    pub fn lose_tree_background_tasks(&self, root_session_id: &str) -> Result<Vec<String>> {
        let now = current_timestamp();
        self.persist_many_with_outbox("sessions", &now, |conn| {
            lose_background_tasks(conn, LostBackgroundTasks::Tree(root_session_id), &now)
        })
    }

    /// [`Self::background_tasks_of`] for one session.
    pub fn session_background_tasks(&self, session_id: &str) -> Result<Vec<BackgroundTaskRecord>> {
        Ok(self
            .background_tasks_of(&[session_id])?
            .remove(session_id)
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with_sessions(dir: &tempfile::TempDir, sessions: &[(&str, &str)]) -> StateStore {
        let store = StateStore::open(dir.path().join("state.sqlite")).expect("open state");
        store.migrate().expect("migrate");
        for (id, target_id) in sessions {
            let record = NewSessionRecord {
                id: (*id).to_owned(),
                agent_id: (*target_id).to_owned(),
                cwd: "/work".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            };
            store
                .insert_session_for_target(target_id, format!("agent_{id}"), record)
                .expect("session inserted");
        }
        store
    }

    /// A subagent of `parent`, announced live.
    fn announce_subagent(store: &StateStore, parent: &str) -> String {
        let patch = SubagentPatch {
            agent_session_id: "agent_child".to_owned(),
            title: FieldPatch::Keep,
            description: FieldPatch::Keep,
            state_json: FieldPatch::Keep,
            cancel_granted: None,
        };
        match store.record_subagent_update(parent, "{}", patch, &[]) {
            Ok(SubagentApplied::Announced {
                child_session_id, ..
            }) => child_session_id,
            other => panic!("expected an announcement, got {other:?}"),
        }
    }

    fn record(store: &StateStore, session_id: &str, change: BackgroundTaskChange) -> bool {
        store
            .record_background_task_change(session_id, &change, &[])
            .expect("change recorded")
    }

    fn started() -> BackgroundTaskChange {
        BackgroundTaskChange::Started {
            tool_call_id: "call_1".to_owned(),
            title: Some("npm run dev".to_owned()),
            cwd: Some("/work".to_owned()),
        }
    }

    fn exited(exit_code: Option<i64>) -> BackgroundTaskChange {
        BackgroundTaskChange::Exited {
            tool_call_id: "call_1".to_owned(),
            exit_code,
        }
    }

    fn state_of(store: &StateStore, session_id: &str) -> Option<String> {
        let tasks = store.session_background_tasks(session_id).expect("tasks");
        tasks.into_iter().next().map(|task| task.state)
    }

    #[test]
    fn a_live_task_runs_until_its_exit_and_a_replayed_one_never_starts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_with_sessions(&dir, &[("sess_root", "target_a")]);
        let child = announce_subagent(&store, "sess_root");
        let replaying = ["sess_root".to_owned()];
        for session_id in ["sess_root", child.as_str()] {
            let replayed = store.record_background_task_change(session_id, &started(), &replaying);
            assert!(!replayed.expect("replayed start"));
        }
        assert_eq!(state_of(&store, &child), None);

        let before = store.get_session("sess_root").expect("read").expect("row");
        assert!(record(&store, "sess_root", started()));
        let after = store.get_session("sess_root").expect("read").expect("row");
        assert!(after.change_seq > before.change_seq);
        assert!(record(&store, "sess_root", exited(Some(2))));
        assert!(!record(&store, "sess_root", started()));
        assert!(!record(&store, "sess_root", exited(None)));
        let task = &store.session_background_tasks("sess_root").expect("tasks")[0];
        assert_eq!((task.state.as_str(), task.exit_code), ("exited", Some(2)));
    }

    #[test]
    fn a_closed_tree_loses_its_tasks_and_a_deleted_root_drops_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = [("sess_root", "target_a"), ("sess_other", "target_a")];
        let store = store_with_sessions(&dir, &sessions);
        let child = announce_subagent(&store, "sess_root");
        for session_id in ["sess_root", child.as_str(), "sess_other"] {
            record(&store, session_id, started());
        }

        let mut lost = store.lose_tree_background_tasks("sess_root").expect("lose");
        lost.sort();
        let mut expected = vec!["sess_root".to_owned(), child.clone()];
        expected.sort();
        assert_eq!(lost, expected);
        assert_eq!(state_of(&store, &child).as_deref(), Some("lost"));
        assert_eq!(state_of(&store, "sess_other").as_deref(), Some("running"));

        store.delete_session("sess_root").expect("delete");
        assert_eq!(state_of(&store, &child), None);
    }

    #[test]
    fn a_reconcile_loses_the_running_tasks_of_its_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store_with_sessions(&dir, &[("sess_a", "target_a"), ("sess_b", "target_b")]);
        record(&store, "sess_a", started());
        record(&store, "sess_b", started());

        let reconciled = store.reconcile_orphaned_sessions(Some("target_a"));
        reconciled.expect("reconcile");
        assert_eq!(state_of(&store, "sess_a").as_deref(), Some("lost"));
        assert_eq!(state_of(&store, "sess_b").as_deref(), Some("running"));
        store.reconcile_orphaned_sessions(None).expect("all");
        assert_eq!(state_of(&store, "sess_b").as_deref(), Some("lost"));
    }
}
