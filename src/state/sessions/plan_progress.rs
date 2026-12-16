//! The latest plan each session's agent reported, kept as counts by entry status on the session
//! row, from live `plan` updates only: a replay never rewrites it.

use super::*;

impl StateStore {
    /// Record the progress of the plan a live update reported for `session_id`, skipping one from
    /// a tree in `replaying_roots`. A plan without entries clears it. Returns whether it changed.
    pub fn record_plan_progress(
        &self,
        session_id: &str,
        progress: PlanProgress,
        replaying_roots: &[String],
    ) -> Result<bool> {
        let now = current_timestamp();
        let stored = (progress.total > 0).then_some(progress);
        let changed = self.persist_many_with_outbox("sessions", &now, |conn| {
            let root_session_id = super::subagents::root_session_of(conn, session_id)?;
            if replaying_roots.contains(&root_session_id) {
                return Ok(Vec::new());
            }
            let affected = conn.execute(
                r#"
                UPDATE sessions
                SET plan_total = ?1, plan_completed = ?2, plan_in_progress = ?3
                WHERE id = ?4
                  AND NOT (plan_total IS ?1 AND plan_completed IS ?2 AND plan_in_progress IS ?3)
                "#,
                params![
                    stored.map(|stored| stored.total),
                    stored.map(|stored| stored.completed),
                    stored.map(|stored| stored.in_progress),
                    session_id
                ],
            )?;
            if affected == 0 {
                return Ok(Vec::new());
            }
            bump_session_change(conn, session_id)?;
            Ok(vec![session_id.to_owned()])
        })?;
        Ok(!changed.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREE_STEPS: PlanProgress = PlanProgress {
        total: 3,
        completed: 1,
        in_progress: 1,
    };

    /// A store holding `sess_root` and one subagent it announced live, whose id is returned.
    fn store_with_subagent(dir: &tempfile::TempDir) -> (StateStore, String) {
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
        let patch = SubagentPatch {
            agent_session_id: "agent_child".to_owned(),
            title: FieldPatch::Keep,
            description: FieldPatch::Keep,
            state_json: FieldPatch::Keep,
            cancel_granted: None,
        };
        match store.record_subagent_update("sess_root", "{}", patch, &[]) {
            Ok(SubagentApplied::Announced {
                child_session_id, ..
            }) => (store, child_session_id),
            other => panic!("expected an announcement, got {other:?}"),
        }
    }

    #[test]
    fn a_live_plan_sets_the_progress_until_an_empty_one_clears_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, child) = store_with_subagent(&dir);
        let session = || store.get_session(&child).expect("read").expect("row");
        let record = |progress, replaying: &[String]| {
            store
                .record_plan_progress(&child, progress, replaying)
                .expect("plan recorded")
        };
        assert_eq!(session().plan_progress, None);
        assert!(!record(THREE_STEPS, &["sess_root".to_owned()]));
        assert_eq!(session().plan_progress, None);

        let before = session().change_seq;
        assert!(record(THREE_STEPS, &[]));
        assert!(session().change_seq > before);
        assert!(!record(THREE_STEPS, &[]));
        let listed = store
            .query_sessions(SessionFilter {
                limit: 10,
                tree: SessionTree::All,
                ..Default::default()
            })
            .expect("list");
        let status = store
            .query_session_status_window("2000-01-01T00:00:00Z", None, SessionTree::All, 10)
            .expect("status window");
        let listed_child = listed.iter().find(|row| row.id == child).expect("list row");
        assert_eq!(listed_child.plan_progress, Some(THREE_STEPS));
        let status_child = status.iter().find(|row| row.id == child).expect("status");
        assert_eq!(status_child.plan_progress, Some(THREE_STEPS));

        assert!(record(PlanProgress::default(), &[]));
        assert_eq!(session().plan_progress, None);
        assert!(!record(PlanProgress::default(), &[]));
    }
}
