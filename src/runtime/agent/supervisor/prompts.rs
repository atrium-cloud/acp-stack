//! Prompt submission, cancellation, and the in-flight prompt registry.

use super::sessions::{SessionAttachKind, fetch_open_session};
use super::*;
use crate::state::SubagentRecord;

impl AgentSupervisor {
    /// `POST /v1/sessions/{id}/prompt`. Fire-and-forget: inserts a `pending`
    /// row, spawns the task that drives ACP `session/prompt`, and returns the
    /// prompt id immediately for clients to poll.
    ///
    /// `open_mcp_servers` and `workspace_root` are the re-attach inputs: a
    /// session the running adapter has not opened is re-attached through
    /// `session/resume` or `session/load` before the prompt is dispatched, and
    /// that call carries the same admin-configured MCP servers the resume route
    /// sends. The servers are resolved only on that path, so a warm prompt
    /// never depends on the secret store or on MCP command paths.
    pub async fn submit_prompt(
        &self,
        session_id: &str,
        prompt_blocks: Vec<ContentBlock>,
        prompt_json: String,
        open_mcp_servers: impl FnOnce() -> Result<PartitionedMcpServers>,
        workspace_root: &str,
        state: &StateHandle,
    ) -> Result<PromptRecord> {
        let _dispatch_guard = self.dispatch_gate.read().await;
        let _session_guard = self.session_locks.lock(session_id).await;
        let bridge = self.bridge().await?;
        let agent_session_id = fetch_open_session(state, session_id)
            .await?
            .agent_session_id;
        // One ACP session drives one turn at a time: a second prompt would
        // race the live one on the same agent session, and its `session/cancel`
        // would be ambiguous. Reap first so a finished-but-unreaped task does
        // not read as live. This check is local, so it runs before any
        // re-attach: a refused submission never reaches the agent.
        self.reap_finished().await;
        if !self
            .live_prompts_for_session(session_id, state)
            .await?
            .is_empty()
        {
            return Err(StackError::PromptInFlight {
                session_id: session_id.to_owned(),
            });
        }
        // An adapter only holds the sessions its own process opened, so a row
        // this bridge has never attached must be re-attached before the prompt
        // goes out; `attach_session` is what promotes it to `active` and writes
        // the `session.resumed`/`session.loaded` event.
        if bridge.has_attached_session(&agent_session_id).await {
            // Written unconditionally so `updated_at` records this submission
            // and an aged-but-active session cannot be swept between this gate
            // and the prompt insert below.
            let active_session_id = session_id.to_owned();
            state
                .write(move |store| {
                    store.update_session_status(&active_session_id, SESSION_STATUS_ACTIVE)
                })
                .await?;
        } else {
            self.reattach_for_prompt(session_id, &bridge, open_mcp_servers, workspace_root, state)
                .await?;
        }
        // The previous turn's trailing chunks may still sit in the sink's
        // writer queue after its prompt task settled. Wait them out so the
        // user row below lands after every row of the turn before it.
        bridge.drain_session_events().await;
        // Chunks can still land after a cancel, and a load replays old cursors, so the
        // slot is emptied here as well as at settle: this turn anchors only on its own.
        bridge.take_turn_anchors(&agent_session_id).await;
        let prompt_id = next_prompt_id();
        let message_id = next_prompt_message_id();
        let (record, prompt_blocks) = {
            let session_id = session_id.to_owned();
            let agent_session_id = agent_session_id.clone();
            let prompt_id = prompt_id.clone();
            let message_id = message_id.clone();
            state
                .write(move |store| {
                    let record = store.insert_prompt_with_message_id(
                        NewPromptRecord {
                            id: prompt_id.clone(),
                            session_id: session_id.clone(),
                            prompt_json,
                        },
                        Some(message_id.clone()),
                    )?;
                    // Written before the ACP request is dispatched, so the user's turn
                    // always precedes that turn's agent output in the event log.
                    append_user_prompt_events(
                        store,
                        &session_id,
                        &agent_session_id,
                        &message_id,
                        &prompt_id,
                        &prompt_blocks,
                    );
                    Ok((record, prompt_blocks))
                })
                .await?
        };

        let cancel = CancellationToken::new();
        let cancel_inner = cancel.clone();
        let state_clone = state.clone();
        let session_id_owned = session_id.to_owned();
        let prompt_id_owned = prompt_id.clone();
        let message_id_owned = message_id.clone();
        let fork_point_dialect = self.fork_point_dialect().await;
        let agent_session_id_owned = agent_session_id.clone();
        let acp_request = PromptRequest::new(AcpSessionId::new(agent_session_id), prompt_blocks);

        let join = tokio::spawn(async move {
            // A failed `pending -> running` flip is survivable: the row stays
            // `pending` and settle still writes the terminal status.
            let running_prompt_id = prompt_id_owned.clone();
            if let Err(err) = state_clone
                .write(move |store| {
                    store.update_prompt_status(
                        &running_prompt_id,
                        PromptStatus::Running,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                })
                .await
            {
                tracing::warn!(error = %crate::error::report(&err), prompt_id = %prompt_id_owned, "failed to mark prompt running");
            }

            let bridge_call = bridge.prompt_session(acp_request);
            let outcome = tokio::select! {
                result = bridge_call => Outcome::Settled(result.map(Box::new)),
                _ = cancel_inner.cancelled() => Outcome::Cancelled,
            };
            // Trailing chunks can still sit behind the notification worker on any
            // outcome; the anchor and the settle's events follow every accepted one.
            bridge.drain_session_events().await;
            // Taken on every outcome: a failed or cancelled turn leaves no anchor, and its
            // ids must not be recorded as the next turn's.
            let anchors = bridge.take_turn_anchors(&agent_session_id_owned).await;
            if let Outcome::Settled(Ok(response)) = &outcome {
                // The agent can name the prompt's cursor on its response, which needs no
                // anchor; otherwise the cursor it announced for this turn names it.
                let cursor_id = prompt_response_cursor_id(response.meta.as_ref())
                    .map(str::to_owned)
                    .or(anchors.fork_cursor_id);
                // A cursor confirms the point before this prompt is forkable. On the AIR
                // dialect the fork point comes from the anchor recorded below, so a settled
                // turn is the acknowledgement there.
                let acknowledged = cursor_id.is_some()
                    || fork_point_dialect == Some(ForkPointDialect::JetbrainsAir);
                if acknowledged {
                    let acknowledged_prompt_id = prompt_id_owned.clone();
                    let acknowledged_message_id = message_id_owned.clone();
                    if let Err(err) = state_clone
                        .write(move |store| {
                            store.acknowledge_prompt_message_id(
                                &acknowledged_prompt_id,
                                &acknowledged_message_id,
                            )
                        })
                        .await
                    {
                        tracing::warn!(
                            error = %crate::error::report(&err),
                            prompt_id = %prompt_id_owned,
                            message_id = %message_id_owned,
                            "failed to acknowledge prompt message id"
                        );
                    }
                }
                if let Some(agent_message_id) = anchors.agent_message_id {
                    let anchored_prompt_id = prompt_id_owned.clone();
                    if let Err(err) = state_clone
                        .write(move |store| {
                            store.record_prompt_agent_message_id(
                                &anchored_prompt_id,
                                &agent_message_id,
                            )
                        })
                        .await
                    {
                        tracing::warn!(
                            error = %crate::error::report(&err),
                            prompt_id = %prompt_id_owned,
                            "failed to record the agent message id anchoring this turn"
                        );
                    }
                }
                if let Some(cursor_id) = cursor_id {
                    let cursor_prompt_id = prompt_id_owned.clone();
                    if let Err(err) = state_clone
                        .write(move |store| {
                            store.set_prompt_cursor_id(&cursor_prompt_id, Some(&cursor_id))
                        })
                        .await
                    {
                        tracing::warn!(
                            error = %crate::error::report(&err),
                            prompt_id = %prompt_id_owned,
                            "failed to record the session cursor before this prompt"
                        );
                    }
                }
            }

            // The session-event emit must follow the row write so subscribers
            // observe consistent SQL state.
            let replaces_stall = outcome.replaces_stall();
            let terminal = build_terminal_outcome_with_prompt_id(outcome, Some(&prompt_id_owned));

            // The settle and its session events share one job; a failed event is logged
            // and leaves the terminal row in place.
            let settled_prompt_id = prompt_id_owned.clone();
            let settled = state_clone
                .write(move |store| {
                    let prompt_id_owned = settled_prompt_id;
                    let settle = store.settle_prompt(
                        &prompt_id_owned,
                        &terminal.settlement(),
                        replaces_stall,
                    )?;
                    let stall_resolved = match settle {
                        PromptSettle::Applied => None,
                        PromptSettle::ReplacedStall => {
                            Some(terminal.stall_resolved_event(&prompt_id_owned))
                        }
                        PromptSettle::AlreadyTerminal => {
                            tracing::warn!(
                                prompt_id = %prompt_id_owned,
                                terminal_status = %terminal.status.as_str(),
                                "skipping terminal prompt event because prompt row was already terminal"
                            );
                            return Ok(());
                        }
                    };
                    let settled = terminal.settled_event(&prompt_id_owned);
                    for event in stall_resolved
                        .iter()
                        .chain(terminal.session_event.as_ref())
                        .chain(std::iter::once(&settled))
                    {
                        if let Err(err) = store.append_session_event_with_source(
                            &session_id_owned,
                            event.level,
                            event.kind,
                            event.source,
                            event.message,
                            &event.payload_json,
                        ) {
                            tracing::warn!(
                                error = %crate::error::report(&err),
                                prompt_id = %prompt_id_owned,
                                session_id = %session_id_owned,
                                event_kind = event.kind,
                                "failed to record terminal prompt session event"
                            );
                        }
                    }
                    Ok(())
                })
                .await;
            if let Err(err) = settled {
                tracing::warn!(
                    error = %crate::error::report(&err),
                    prompt_id = %prompt_id_owned,
                    "failed to record terminal prompt status"
                );
            }
        });

        self.prompts.lock().await.insert(
            prompt_id.clone(),
            PromptHandle {
                cancel,
                join,
                session_id: session_id.to_owned(),
            },
        );
        self.reap_finished().await;
        Ok(record)
    }

    /// Re-open a session on the running adapter so the prompt about to be
    /// dispatched lands on a session the agent holds. `session/resume` is
    /// preferred because it restores the turn history the session already has;
    /// `session/load` is the fallback for adapters that advertise only it. The
    /// cwd is the stored session cwd, so a re-attach never relocates a session.
    async fn reattach_for_prompt(
        &self,
        session_id: &str,
        bridge: &AcpBridge,
        open_mcp_servers: impl FnOnce() -> Result<PartitionedMcpServers>,
        workspace_root: &str,
        state: &StateHandle,
    ) -> Result<()> {
        let kind = if bridge.capabilities().supports_resume_session() {
            SessionAttachKind::Resume
        } else if bridge.capabilities().supports_load_session() {
            SessionAttachKind::Load
        } else {
            // Dispatching anyway would send `session/prompt` for a session id
            // the adapter has never heard of, which it rejects with a message
            // the prompt row is not allowed to carry.
            return Err(StackError::SessionReattachUnsupported {
                id: session_id.to_owned(),
            });
        };
        tracing::info!(
            session_id,
            method = kind.acp_method(),
            "re-attaching a session the running agent has not opened before prompting it"
        );
        let mcp_servers = open_mcp_servers()?;
        self.attach_session(session_id, None, mcp_servers, workspace_root, state, kind)
            .await?;
        Ok(())
    }

    /// `POST /v1/sessions/{id}/cancel`. ACP `session/cancel` goes out, the
    /// session's outstanding permission requests are answered `cancelled`, then
    /// the live prompt must actually settle as `cancelled` within
    /// [`PROMPT_CANCEL_SETTLE_BUDGET`] for this to succeed. The agent owns the
    /// turn: firing our own cancellation token here would write `cancelled`
    /// rows for an agent that ignored the notification and is still working.
    pub async fn cancel_session(
        &self,
        session_id: &str,
        state: &StateHandle,
        permissions: &PermissionService,
    ) -> Result<()> {
        // Both guards are held only across collect-and-send: the session lock makes a
        // prompt submitted to this session concurrently either land before the ids are
        // collected or be rejected as in-flight. They are dropped before the settle
        // wait so a turn that ignores cancellation cannot block stops or restarts for
        // the whole settle budget. A submit racing the wait still sees this turn's row
        // as non-terminal and is refused by the in-flight guard, not by these locks.
        let dispatch_guard = self.dispatch_gate.read().await;
        let session_guard = self.session_locks.lock(session_id).await;
        let bridge = self.bridge().await?;
        let lookup_session_id = session_id.to_owned();
        let (session, subagent) = state
            .read(move |store| {
                Ok((
                    store.get_session(&lookup_session_id)?,
                    store.get_subagent(&lookup_session_id)?,
                ))
            })
            .await?;
        let session = session.ok_or_else(|| StackError::SessionNotFound {
            id: session_id.to_owned(),
        })?;
        if let Some(subagent) = subagent {
            return cancel_subagent(&bridge, session, subagent, state, permissions).await;
        }
        let agent_session_id = session.agent_session_id;
        let live_prompts = self.live_prompts_for_session(session_id, state).await?;
        bridge
            .cancel_session(AcpSessionId::new(agent_session_id.clone()))
            .await?;
        drop(session_guard);
        drop(dispatch_guard);

        let observed = self
            .await_prompt_settle(session_id, &live_prompts, state, permissions)
            .await?;
        let verdict = cancel_settle_verdict(&observed);
        if verdict != CancelSettleVerdict::Cancelled {
            tracing::warn!(
                session_id,
                verdict = verdict.as_str(),
                prompts = live_prompts.len(),
                "agent did not settle the turn as cancelled"
            );
            // Nothing is torn down on failure: a turn that never settled keeps
            // its handle and its unfired token so a retry can cancel it again,
            // and one that settled on its own terms is already terminal, so
            // later liveness checks skip its handle anyway.
            return Err(StackError::agent_request_failed(
                "session/cancel",
                format!("prompt did not settle as cancelled ({})", verdict.as_str()),
            ));
        }
        self.forget_prompts(&live_prompts).await;

        let session_id = session_id.to_owned();
        state
            .write(move |store| {
                store.append_session_event(
                    &session_id,
                    "info",
                    EVENT_KIND_SESSION_CANCEL_REQUESTED,
                    "cancel requested",
                    &json!({ "agent_session_id": agent_session_id }).to_string(),
                )?;
                Ok(())
            })
            .await
    }

    /// Prompts for `session_id` this process is still driving: their task has
    /// not finished AND their durable row is not terminal. Both halves matter.
    /// Without the registry check a row orphaned by an earlier crash would look
    /// live forever; without the row check a task parked on an ACP future the
    /// stale-prompt sweeper already wrote off as `stalled` would block every
    /// later submission and cancel on that session until the agent restarts.
    async fn live_prompts_for_session(
        &self,
        session_id: &str,
        state: &StateHandle,
    ) -> Result<Vec<String>> {
        let registered = self.registered_prompts_for_session(session_id).await;
        if registered.is_empty() {
            return Ok(Vec::new());
        }
        state
            .read(move |store| {
                let mut live = Vec::with_capacity(registered.len());
                for prompt_id in registered {
                    // A row deleted underneath us belongs to a session teardown, not to
                    // a turn anything still has to wait for.
                    let Some(record) = store.get_prompt(&prompt_id)? else {
                        continue;
                    };
                    if !record.status.parse::<PromptStatus>()?.terminal() {
                        live.push(prompt_id);
                    }
                }
                Ok(live)
            })
            .await
    }

    /// Prompt ids for `session_id` whose background task has not finished.
    async fn registered_prompts_for_session(&self, session_id: &str) -> Vec<String> {
        let prompts = self.prompts.lock().await;
        prompts
            .iter()
            .filter(|(_, handle)| handle.session_id == session_id && !handle.join.is_finished())
            .map(|(prompt_id, _)| prompt_id.clone())
            .collect()
    }

    /// Poll each prompt row until it is terminal or the budget expires. `None`
    /// marks a prompt that never settled. Each pass is one read job, so the
    /// prompt task's own terminal write is visible on the next pass once committed.
    ///
    /// Every pass first answers the session's outstanding
    /// `session/request_permission` calls with the `cancelled` outcome, which
    /// the ACP cancellation contract requires of the client. An agent parked on
    /// a permission it raised cannot end its turn until that answer arrives, so
    /// without the sweep the wait below could only ever time out. It repeats
    /// per pass because the agent may raise a fresh request in the window
    /// between the notification going out and the turn unwinding.
    async fn await_prompt_settle(
        &self,
        session_id: &str,
        prompt_ids: &[String],
        state: &StateHandle,
        permissions: &PermissionService,
    ) -> Result<Vec<Option<PromptStatus>>> {
        let deadline = tokio::time::Instant::now() + PROMPT_CANCEL_SETTLE_BUDGET;
        let mut observed: Vec<Option<PromptStatus>> = vec![None; prompt_ids.len()];
        let mut sweep_failure_logged = false;
        loop {
            // A failed sweep is left to the next pass rather than ending the
            // wait early: the route answers on the settle verdict, and a
            // failure that persists reaches the caller as that verdict once the
            // budget expires. Logged once per wait so a persistent failure
            // does not warn on every 50ms pass.
            if let Err(error) = permissions
                .cancel_pending_for_session(session_id, CANCELLED_SESSION_PERMISSION_REASON)
                .await
                && !sweep_failure_logged
            {
                tracing::warn!(
                    error = %crate::error::report(&error),
                    session_id,
                    "failed to settle pending permissions while waiting out a session cancel"
                );
                sweep_failure_logged = true;
            }
            let pending: Vec<(usize, String)> = observed
                .iter()
                .zip(prompt_ids)
                .enumerate()
                .filter(|(_, (slot, _))| slot.is_none())
                .map(|(index, (_, prompt_id))| (index, prompt_id.clone()))
                .collect();
            let settled = state
                .read(move |store| {
                    let mut settled = Vec::new();
                    for (index, prompt_id) in pending {
                        let record = store
                            .get_prompt(&prompt_id)?
                            .ok_or(StackError::PromptNotFound { id: prompt_id })?;
                        let status: PromptStatus = record.status.parse()?;
                        if status.terminal() {
                            settled.push((index, status));
                        }
                    }
                    Ok(settled)
                })
                .await?;
            for (index, status) in settled {
                observed[index] = Some(status);
            }
            if observed.iter().all(Option::is_some) || tokio::time::Instant::now() >= deadline {
                return Ok(observed);
            }
            tokio::time::sleep(PROMPT_CANCEL_SETTLE_POLL_INTERVAL).await;
        }
    }

    /// Drop settled prompts from the registry. Their terminal row and its
    /// companion session event are already durable (both commit in one state
    /// write job, which had to commit for the status to be observed), so
    /// detaching the task by dropping its `JoinHandle` loses nothing.
    async fn forget_prompts(&self, prompt_ids: &[String]) {
        let mut prompts = self.prompts.lock().await;
        for prompt_id in prompt_ids {
            prompts.remove(prompt_id);
        }
    }

    pub(super) async fn cancel_prompts_for_session(&self, session_id: &str) {
        let prompts = self.prompts.lock().await;
        for handle in prompts.values() {
            if handle.session_id == session_id {
                handle.cancel.cancel();
            }
        }
    }

    pub(super) async fn cancel_all_prompts(&self) {
        // Drain handles out of the map before awaiting: the tasks may
        // re-enter the registry via `reap_finished` from other paths.
        let handles: Vec<(String, PromptHandle)> = {
            let mut prompts = self.prompts.lock().await;
            prompts.drain().collect()
        };
        for (_, handle) in &handles {
            handle.cancel.cancel();
        }
        // Await each task so terminal `prompts` rows are written before
        // shutdown returns, bounded so a stuck task cannot delay teardown.
        let deadline = tokio::time::Instant::now() + PROMPT_DRAIN_BUDGET;
        for (prompt_id, handle) in handles {
            let PromptHandle {
                join, session_id, ..
            } = handle;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, join).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %crate::error::report(&err),
                        prompt_id,
                        session_id,
                        "prompt task panicked during drain",
                    );
                }
                Err(_) => {
                    // Dropping the JoinHandle detaches the already-cancelled
                    // task; the imminent bridge teardown makes it settle.
                    tracing::warn!(
                        prompt_id,
                        session_id,
                        "prompt task did not settle within drain budget"
                    );
                }
            }
        }
    }

    async fn reap_finished(&self) {
        let finished: Vec<(String, PromptHandle)> = {
            let mut prompts = self.prompts.lock().await;
            let finished_ids: Vec<String> = prompts
                .iter()
                .filter(|(_, handle)| handle.join.is_finished())
                .map(|(prompt_id, _)| prompt_id.clone())
                .collect();
            finished_ids
                .into_iter()
                .filter_map(|prompt_id| {
                    prompts.remove(&prompt_id).map(|handle| (prompt_id, handle))
                })
                .collect()
        };
        // Each task has finished, so these awaits return at once; awaiting is the only way to
        // see whether one panicked.
        for (prompt_id, handle) in finished {
            let PromptHandle {
                join, session_id, ..
            } = handle;
            if let Err(error) = join.await {
                tracing::error!(
                    error = %crate::error::report(&error),
                    prompt_id,
                    session_id,
                    "prompt task panicked; the stale-prompt sweeper settles its row",
                );
            }
        }
    }
}

/// A subagent's cancel, which only the agent's per-subagent grant on the live connection
/// allows. The subagent confirms through its reported work state rather than a prompt
/// response, so nothing here waits for it to settle.
async fn cancel_subagent(
    bridge: &AcpBridge,
    session: SessionRecord,
    subagent: SubagentRecord,
    state: &StateHandle,
    permissions: &PermissionService,
) -> Result<()> {
    let root_session_id = subagent.root_session_id.clone();
    let root = state
        .read(move |store| store.get_session(&root_session_id))
        .await?
        .ok_or_else(|| StackError::SessionNotFound {
            id: subagent.root_session_id.clone(),
        })?;
    if !subagent.cancel_granted || !bridge.has_settled_attach(&root.agent_session_id).await {
        return Err(StackError::SubagentCancelUnavailable { id: session.id });
    }
    bridge
        .cancel_session(AcpSessionId::new(session.agent_session_id.clone()))
        .await?;
    // ACP has the client answer the cancelled session's open requests itself.
    if let Err(error) = permissions
        .cancel_pending_for_session(&session.id, CANCELLED_SESSION_PERMISSION_REASON)
        .await
    {
        tracing::warn!(
            error = %crate::error::report(&error),
            session_id = %session.id,
            "failed to settle a cancelled subagent's pending permissions"
        );
    }
    state
        .write(move |store| {
            store.append_session_event(
                &session.id,
                "info",
                EVENT_KIND_SESSION_CANCEL_REQUESTED,
                "cancel requested",
                &json!({ "agent_session_id": session.agent_session_id }).to_string(),
            )?;
            Ok(())
        })
        .await
}

/// Event message on a durable user-prompt row. The prompt text lives in the
/// payload only, so the message stays a fixed label across every prompt.
const USER_PROMPT_EVENT_MESSAGE: &str = "user prompt accepted";

/// Record the accepted prompt as `session.update` rows in ACP's own
/// `user_message_chunk` shape, one per content block, all sharing the prompt's
/// message id. A failed append is logged rather than propagated: the prompt row
/// is already durable and the turn is about to be dispatched, so refusing the
/// submission here would cost the user a turn to buy back one log row.
fn append_user_prompt_events(
    store: &StateStore,
    session_id: &str,
    agent_session_id: &str,
    message_id: &str,
    prompt_id: &str,
    prompt_blocks: &[ContentBlock],
) {
    for block in prompt_blocks {
        let payload =
            match user_prompt_chunk_payload(agent_session_id, message_id, prompt_id, block.clone())
            {
                Ok(payload) => payload,
                Err(err) => {
                    tracing::warn!(
                        error = %crate::error::report(&err),
                        prompt_id,
                        session_id,
                        "failed to encode the user prompt chunk event"
                    );
                    continue;
                }
            };
        if let Err(err) = store.append_session_event_with_source(
            session_id,
            "info",
            EVENT_KIND_SESSION_UPDATE,
            EVENT_SOURCE_SYSTEM,
            USER_PROMPT_EVENT_MESSAGE,
            &payload,
        ) {
            tracing::warn!(
                error = %crate::error::report(&err),
                prompt_id,
                session_id,
                "failed to record the user prompt session event"
            );
        }
    }
}

/// What the prompt rows observed after `session/cancel` say about the agent's
/// response to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelSettleVerdict {
    /// Every live prompt ended as `cancelled`: the agent honored the request.
    Cancelled,
    /// A prompt reached a terminal status that is not `cancelled`, so the turn
    /// ended on the agent's own terms rather than because of the cancel.
    SettledOtherwise,
    /// A prompt was still running when the budget expired.
    TimedOut,
}

impl CancelSettleVerdict {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::SettledOtherwise => "settled_otherwise",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Decide a cancel from the statuses observed for its live prompts, where
/// `None` is a prompt that never reached a terminal status. No live prompts
/// means the notification had nothing to interrupt, which is a success: the
/// route is idempotent.
fn cancel_settle_verdict(observed: &[Option<PromptStatus>]) -> CancelSettleVerdict {
    if observed.iter().any(Option::is_none) {
        return CancelSettleVerdict::TimedOut;
    }
    if observed
        .iter()
        .all(|status| *status == Some(PromptStatus::Cancelled))
    {
        CancelSettleVerdict::Cancelled
    } else {
        CancelSettleVerdict::SettledOtherwise
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::FutureExt;

    use crate::config::{AcpPromptAction, PermissionTimeoutAction};

    const TARGET_ID: &str = "target_locking";
    /// Bound on awaiting a call that must get past the locks, so a regression fails instead of hanging.
    const UNBLOCKED_BUDGET: Duration = Duration::from_secs(5);
    const PERMISSION_TIMEOUT: Duration = Duration::from_secs(60);

    fn started_state() -> (tempfile::TempDir, StateHandle) {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
        store.migrate().expect("migrate");
        let state = StateHandle::start(store).expect("start state handle");
        (tempdir, state)
    }

    async fn submit(
        supervisor: &AgentSupervisor,
        session_id: &str,
        state: &StateHandle,
    ) -> Result<PromptRecord> {
        supervisor
            .submit_prompt(
                session_id,
                Vec::new(),
                "[]".to_owned(),
                || Ok(PartitionedMcpServers::default()),
                "/workspace",
                state,
            )
            .await
    }

    #[tokio::test]
    async fn a_guarded_restart_waits_for_an_in_progress_submission() {
        let (_tempdir, state) = started_state();
        let supervisor = AgentSupervisor::new();
        let event_hub = EventHub::new();
        let submission = supervisor.dispatch_gate.read().await;

        let mut restart =
            Box::pin(supervisor.stop_when_restart_safe(TARGET_ID, &state, &event_hub));
        assert!(
            (&mut restart).now_or_never().is_none(),
            "the restart must not run its idle check while a submission is in progress"
        );

        drop(submission);
        let outcome = tokio::time::timeout(UNBLOCKED_BUDGET, restart)
            .await
            .expect("the restart proceeds once the submission is done")
            .expect("restart");
        assert!(matches!(outcome, Ok(None)), "{outcome:?}");
    }

    #[tokio::test]
    async fn submissions_and_cancels_wait_only_for_their_own_session() {
        let (_tempdir, state) = started_state();
        let supervisor = AgentSupervisor::new();
        let permissions = PermissionService::new(
            state.clone(),
            EventHub::new(),
            PERMISSION_TIMEOUT,
            PermissionTimeoutAction::Deny,
            AcpPromptAction::Ask,
        );
        let busy_dispatch = supervisor.dispatch_gate.read().await;
        let busy_session = supervisor.session_locks.lock("sess_busy").await;

        // With no agent running, a call that gets past both locks fails at the bridge.
        let other =
            tokio::time::timeout(UNBLOCKED_BUDGET, submit(&supervisor, "sess_other", &state))
                .await
                .expect("another session's submission is not held up");
        assert!(
            matches!(other, Err(StackError::AgentNotRunning)),
            "{other:?}"
        );
        let other_cancel = tokio::time::timeout(
            UNBLOCKED_BUDGET,
            supervisor.cancel_session("sess_other", &state, &permissions),
        )
        .await
        .expect("another session's cancel is not held up");
        assert!(
            matches!(other_cancel, Err(StackError::AgentNotRunning)),
            "{other_cancel:?}"
        );

        let mut same = Box::pin(submit(&supervisor, "sess_busy", &state));
        let mut same_cancel =
            Box::pin(supervisor.cancel_session("sess_busy", &state, &permissions));
        assert!((&mut same).now_or_never().is_none());
        assert!((&mut same_cancel).now_or_never().is_none());

        drop(busy_session);
        drop(busy_dispatch);
        let same = tokio::time::timeout(UNBLOCKED_BUDGET, same)
            .await
            .expect("the submission proceeds once its session is released");
        assert!(matches!(same, Err(StackError::AgentNotRunning)), "{same:?}");
        let same_cancel = tokio::time::timeout(UNBLOCKED_BUDGET, same_cancel)
            .await
            .expect("the cancel proceeds once its session is released");
        assert!(
            matches!(same_cancel, Err(StackError::AgentNotRunning)),
            "{same_cancel:?}"
        );
        assert_eq!(supervisor.session_locks.len(), 0);
    }

    /// A row and its `session.created` event, as [`AgentSupervisor::create_session`] writes them.
    async fn create_session(state: &StateHandle, session_id: &str) {
        let session_id = session_id.to_owned();
        state
            .write(move |store| {
                store.insert_session_for_target(
                    TARGET_ID,
                    format!("agent_{session_id}"),
                    NewSessionRecord {
                        id: session_id.clone(),
                        agent_id: TARGET_ID.to_owned(),
                        cwd: "/workspace".to_owned(),
                        title: None,
                        metadata_json: "{}".to_owned(),
                    },
                )?;
                store.append_session_event(
                    &session_id,
                    "info",
                    EVENT_KIND_SESSION_CREATED,
                    "session created",
                    "{}",
                )
            })
            .await
            .expect("session inserted");
    }

    async fn insert_prompt(state: &StateHandle, session_id: &str) {
        let session_id = session_id.to_owned();
        state
            .write(move |store| {
                store.insert_prompt(NewPromptRecord {
                    id: next_prompt_id(),
                    session_id,
                    prompt_json: "[]".to_owned(),
                })
            })
            .await
            .expect("prompt inserted");
    }

    async fn session_exists(state: &StateHandle, session_id: &str) -> bool {
        let session_id = session_id.to_owned();
        state
            .read(move |store| store.get_session(&session_id))
            .await
            .expect("session read")
            .is_some()
    }

    #[tokio::test]
    async fn a_blank_only_delete_spares_a_session_a_submission_prompted_while_it_waited() {
        let (_tempdir, state) = started_state();
        let supervisor = AgentSupervisor::new();
        let permissions = PermissionService::new(
            state.clone(),
            EventHub::new(),
            PERMISSION_TIMEOUT,
            PermissionTimeoutAction::Deny,
            AcpPromptAction::Ask,
        );
        let delete_blank = |session_id: &'static str| {
            supervisor.delete_blank_session(session_id, &state, &permissions, "session-deleted")
        };
        create_session(&state, "sess_draft").await;
        create_session(&state, "sess_raced").await;

        let submission = supervisor.session_locks.lock("sess_raced").await;
        let mut raced = Box::pin(delete_blank("sess_raced"));
        assert!((&mut raced).now_or_never().is_none());
        insert_prompt(&state, "sess_raced").await;
        drop(submission);
        let raced = tokio::time::timeout(UNBLOCKED_BUDGET, raced)
            .await
            .expect("the delete proceeds once the submission is done")
            .expect("guarded delete");
        assert!(raced.is_none());
        assert!(session_exists(&state, "sess_raced").await);

        // With no agent running, the delete is local only.
        let drafted = delete_blank("sess_draft").await.expect("guarded delete");
        assert!(drafted.is_some());
        assert!(!session_exists(&state, "sess_draft").await);
    }

    #[test]
    fn a_cancel_with_no_live_prompt_succeeds() {
        assert_eq!(cancel_settle_verdict(&[]), CancelSettleVerdict::Cancelled);
    }

    #[test]
    fn every_live_prompt_must_end_cancelled() {
        assert_eq!(
            cancel_settle_verdict(&[Some(PromptStatus::Cancelled), Some(PromptStatus::Cancelled)]),
            CancelSettleVerdict::Cancelled
        );
    }

    #[test]
    fn a_turn_the_agent_finished_on_its_own_terms_is_not_a_cancel() {
        for status in [
            PromptStatus::Completed,
            PromptStatus::Errored,
            PromptStatus::Stalled,
        ] {
            assert_eq!(
                cancel_settle_verdict(&[Some(status)]),
                CancelSettleVerdict::SettledOtherwise,
                "{} must not read as a cancel",
                status.as_str()
            );
        }
    }

    #[test]
    fn a_prompt_that_never_settled_outranks_its_cancelled_siblings() {
        assert_eq!(
            cancel_settle_verdict(&[Some(PromptStatus::Cancelled), None]),
            CancelSettleVerdict::TimedOut
        );
    }
}
