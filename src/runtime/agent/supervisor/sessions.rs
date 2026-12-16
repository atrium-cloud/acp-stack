//! ACP `session/*` dispatch and the durable `sessions` rows that mirror it. Every method
//! persists only after the agent confirms; a local row must never exist for a rejected session.

use super::*;
use crate::runtime::agent::acp_codec::{PendingSessionUpdates, session_config_option_is_current};
use crate::runtime::agent::model_discovery::resolve_advertised_model_value;
use crate::runtime::agent::provider_keys::agent_provider_id_for_provider_id;
use crate::state::PrecedingPromptRecord;
use agent_client_protocol::ErrorCode;
use agent_client_protocol::v1::schema::ForkSessionResponse;

/// The `session.available` reason a detach records.
const SESSION_DETACHED_REASON: &str = "detached";

impl AgentSupervisor {
    /// `POST /v1/sessions`. Dispatches ACP `session/new` and persists a `sessions` row;
    /// mode/model/effort values the agent did not advertise land in `ignored`, not an error.
    pub async fn create_session(
        &self,
        target_id: &str,
        agent: &AgentConfig,
        workspace_root: &str,
        cwd: Option<String>,
        mcp_servers: PartitionedMcpServers,
        state: &StateHandle,
    ) -> Result<SessionAttachOutcome> {
        let bridge = self.bridge().await?;
        let resolved_cwd = resolve_session_cwd(cwd, workspace_root)?;
        let cwd_path = PathBuf::from(&resolved_cwd);
        let PartitionedMcpServers { accepted, skipped } =
            bridge.capabilities().partition_mcp_servers(mcp_servers)?;
        let accepted_names = crate::runtime::agent::mcp::server_names(&accepted);
        let list_sync_gate = self.list_sync.gate.lock().await;
        // Any early return below drops `pending_updates`, which discards what it held.
        let (response, pending_updates) = bridge.new_session(cwd_path, accepted).await?;
        let agent_session_id = response.session_id.0.to_string();
        let mut ignored: Vec<IgnoredFeature> = Vec::new();
        // The snapshot must reflect what was applied, not the pre-provisioning
        // `session/new` state.
        let mut latest_options: Option<Vec<SessionConfigOption>> = None;
        if let Some(mode) = agent.mode.as_deref() {
            match session_mode_selection_for_value(&response, mode) {
                Ok(AgentSessionModeSelection::ConfigOption { config_id }) => {
                    if let Some(refreshed) = provision_session_option(
                        &bridge,
                        &response.session_id,
                        response.config_options.as_deref(),
                        Ok(config_id),
                        mode,
                        IGNORED_FEATURE_AGENT_MODE,
                        "sessionConfig.mode",
                        &mut ignored,
                    )
                    .await?
                    {
                        latest_options = Some(refreshed);
                    }
                }
                Ok(AgentSessionModeSelection::NativeMode { mode_id }) => {
                    let already_current = response
                        .modes
                        .as_ref()
                        .is_some_and(|modes| modes.current_mode_id.0.as_ref() == mode_id);
                    // `session/set_mode` returns no config options, so the
                    // snapshot the model/effort lanes read stays untouched.
                    if already_current {
                        tracing::debug!(
                            mode_id,
                            "session/new already reports the configured mode; skipping session/set_mode"
                        );
                    } else {
                        bridge
                            .set_session_mode(response.session_id.clone(), &mode_id)
                            .await?;
                    }
                }
                // Same softened-miss contract as the config-option lanes: an
                // unadvertised mode lands in `ignored`, a real error propagates.
                Err(error) => {
                    provision_session_option(
                        &bridge,
                        &response.session_id,
                        response.config_options.as_deref(),
                        Err(error),
                        mode,
                        IGNORED_FEATURE_AGENT_MODE,
                        "sessionConfig.mode",
                        &mut ignored,
                    )
                    .await?;
                }
            }
        }
        if let Some(model) = agent.model.as_deref().or_else(|| {
            agent
                .provider
                .as_ref()
                .and_then(|provider| provider.model.as_deref())
        }) {
            if model_applies_from_disk_only(agent) {
                // The harness reads this pin from on-disk config at process start, so the
                // adapter's advertised list is an echo at best and a set can only fail spuriously.
                tracing::debug!(
                    model,
                    "model provisioned on disk; skipping session/set_config_option"
                );
            } else {
                let advertised = latest_options
                    .as_deref()
                    .or(response.config_options.as_deref());
                let mut model = model.to_owned();
                let mut lookup = session_config_id_for_value(
                    advertised,
                    AgentSessionConfigCategory::Model,
                    &model,
                );
                // A literal miss retries the id as `acps agent set` resolves it, so a bare stored
                // id lands on its provider-qualified value; a failed retry keeps the miss.
                if lookup.is_err() {
                    let provider_id = agent.provider.as_ref().and_then(|provider| {
                        agent_provider_id_for_provider_id(&agent.id, &provider.id)
                    });
                    if let Ok(resolved) =
                        resolve_advertised_model_value(&response, provider_id, &model)
                        && let Ok(config_id) = session_config_id_for_value(
                            advertised,
                            AgentSessionConfigCategory::Model,
                            &resolved,
                        )
                    {
                        lookup = Ok(config_id);
                        model = resolved;
                    }
                }
                if let Some(refreshed) = provision_session_option(
                    &bridge,
                    &response.session_id,
                    advertised,
                    lookup,
                    &model,
                    IGNORED_FEATURE_AGENT_MODEL,
                    "sessionConfig.model",
                    &mut ignored,
                )
                .await?
                {
                    latest_options = Some(refreshed);
                }
            }
        }
        // Must run after the model: adapters advertise effort levels for the currently
        // selected model, so an effort option can appear only once the model is set.
        if let Some(effort) = agent.effort.as_deref()
            && effort_value_is_explicit_without_discovery(agent)
        {
            // The pin lives in the harness's on-disk config; the adapter advertises no
            // effort option for this model, so a set would only land in `ignored`.
            tracing::debug!(
                effort,
                "effort provisioned on disk; skipping session/set_config_option"
            );
        } else if let Some(effort) = agent.effort.as_deref() {
            let advertised = latest_options
                .as_deref()
                .or(response.config_options.as_deref());
            if let Some(refreshed) = provision_session_option(
                &bridge,
                &response.session_id,
                advertised,
                session_config_id_for_value(advertised, AgentSessionConfigCategory::Effort, effort),
                effort,
                IGNORED_FEATURE_AGENT_EFFORT,
                "sessionConfig.effort",
                &mut ignored,
            )
            .await?
            {
                latest_options = Some(refreshed);
            }
        }
        // The generic map applies last so the typed lanes stay authoritative for their
        // categories; any miss is an ignored record, never an error.
        for (option_id, configured) in &agent.config_options {
            let advertised = latest_options
                .as_deref()
                .or(response.config_options.as_deref());
            let lookup = resolve_generic_config_option(advertised, option_id, configured);
            let (value, display_value) = match configured {
                crate::config::AgentConfigOptionValue::Bool(value) => (
                    SessionConfigOptionValue::Boolean { value: *value },
                    value.to_string(),
                ),
                crate::config::AgentConfigOptionValue::Text(text) => (
                    SessionConfigOptionValue::ValueId {
                        value: SessionConfigValueId::new(text.clone()),
                    },
                    text.clone(),
                ),
            };
            if let Some(refreshed) = provision_session_option_value(
                &bridge,
                &response.session_id,
                advertised,
                lookup,
                value,
                display_value,
                IGNORED_FEATURE_AGENT_CONFIG_OPTION,
                "sessionConfig.configOption",
                Some(option_id.clone()),
                &mut ignored,
            )
            .await?
            {
                latest_options = Some(refreshed);
            }
        }

        // Persist only after the agent confirms; inserting first would leave a phantom row.
        let record = NewSessionRecord {
            id: next_session_id(),
            agent_id: agent.id.clone(),
            cwd: resolved_cwd,
            title: None,
            metadata_json: "{}".to_owned(),
        };
        let target_id = target_id.to_owned();
        let agent_id = agent.id.clone();
        let advertised = latest_options
            .or(response.config_options)
            .unwrap_or_default();
        let job_ignored = ignored.clone();
        // Only the row insert and its read-back propagate: once the agent confirmed
        // `session/new`, a failed audit or snapshot write must not drop the session row.
        let record = state
            .write(move |store| {
                let inserted =
                    store.insert_session_for_target(&target_id, agent_session_id.clone(), record)?;
                if let Err(error) = store.append_session_event(
                    &inserted.id,
                    "info",
                    EVENT_KIND_SESSION_CREATED,
                    "session created",
                    &json!({
                        "target_id": &target_id,
                        "agent_id": &agent_id,
                        "agent_session_id": &agent_session_id,
                        "cwd": &inserted.cwd,
                    })
                    .to_string(),
                ) {
                    tracing::warn!(%error, session = %inserted.id, "session.created event write failed");
                }
                if let Err(error) = append_mcp_skipped_event(store, &inserted.id, &skipped) {
                    tracing::warn!(%error, session = %inserted.id, "mcp skipped event write failed");
                }
                if let Err(error) =
                    append_capability_ignored_event(store, &inserted.id, &job_ignored)
                {
                    tracing::warn!(%error, session = %inserted.id, "capability ignored event write failed");
                }
                store_advertised_config_options(store, &inserted.id, &advertised);
                // Re-read so the response carries the change and event positions the
                // writes above advanced.
                store
                    .get_session(&inserted.id)?
                    .ok_or_else(|| StackError::SessionNotFound {
                        id: inserted.id.clone(),
                    })
            })
            .await?;
        drop(list_sync_gate);
        pending_updates.release(&record.id).await;
        Ok(SessionAttachOutcome {
            record,
            attached_mcp: accepted_names,
            ignored,
        })
    }

    /// `POST /v1/sessions/{id}/load`. `ignored` is always empty: provisioning happens at create.
    pub async fn load_session(
        &self,
        session_id: &str,
        cwd: Option<String>,
        mcp_servers: PartitionedMcpServers,
        workspace_root: &str,
        state: &StateHandle,
    ) -> Result<SessionAttachOutcome> {
        self.attach_session(
            session_id,
            cwd,
            mcp_servers,
            workspace_root,
            state,
            SessionAttachKind::Load,
        )
        .await
    }

    /// `POST /v1/sessions/{id}/resume`. `ignored` is always empty: provisioning happens at create.
    pub async fn resume_session(
        &self,
        session_id: &str,
        cwd: Option<String>,
        mcp_servers: PartitionedMcpServers,
        workspace_root: &str,
        state: &StateHandle,
    ) -> Result<SessionAttachOutcome> {
        self.attach_session(
            session_id,
            cwd,
            mcp_servers,
            workspace_root,
            state,
            SessionAttachKind::Resume,
        )
        .await
    }

    /// Shared body of [`Self::load_session`] and [`Self::resume_session`], also
    /// used by the prompt path to re-attach a session the running adapter has
    /// not opened.
    pub(super) async fn attach_session(
        &self,
        session_id: &str,
        cwd: Option<String>,
        mcp_servers: PartitionedMcpServers,
        workspace_root: &str,
        state: &StateHandle,
        kind: SessionAttachKind,
    ) -> Result<SessionAttachOutcome> {
        let bridge = self.bridge().await?;
        let record = fetch_open_session(state, session_id).await?;
        let explicit_cwd = cwd.is_some();
        let requested_cwd =
            cwd.unwrap_or_else(|| stored_or_workspace_cwd(&record.cwd, workspace_root));
        let resolved_cwd = resolve_session_cwd(Some(requested_cwd), workspace_root)?;
        let PartitionedMcpServers { accepted, skipped } =
            bridge.capabilities().partition_mcp_servers(mcp_servers)?;
        let accepted_names = crate::runtime::agent::mcp::server_names(&accepted);
        let acp_session_id = AcpSessionId::new(record.agent_session_id.clone());
        let acp_cwd = PathBuf::from(&resolved_cwd);
        match kind {
            SessionAttachKind::Load => {
                bridge
                    .load_session(acp_session_id, acp_cwd, accepted)
                    .await?;
            }
            SessionAttachKind::Resume => {
                bridge
                    .resume_session(acp_session_id, acp_cwd, accepted)
                    .await?;
            }
        }
        let (event_kind, event_message) = match kind {
            SessionAttachKind::Load => ("session.loaded", "session loaded"),
            SessionAttachKind::Resume => ("session.resumed", "session resumed"),
        };
        let session_id = session_id.to_owned();
        // Only the status flip and its read-back propagate: once the agent attached the
        // session, a failed audit write must not leave the row out of date.
        let record = state
            .write(move |store| {
                if explicit_cwd {
                    store.update_session_status_and_cwd(
                        &session_id,
                        SESSION_STATUS_ACTIVE,
                        &resolved_cwd,
                    )?;
                } else {
                    store.update_session_status(&session_id, SESSION_STATUS_ACTIVE)?;
                }
                if let Err(error) = append_mcp_skipped_event(store, &session_id, &skipped) {
                    tracing::warn!(%error, session = %session_id, "mcp skipped event write failed");
                }
                if let Err(error) = store.append_session_event(
                    &session_id,
                    "info",
                    event_kind,
                    event_message,
                    &json!({ "agent_session_id": record.agent_session_id, "cwd": resolved_cwd })
                        .to_string(),
                ) {
                    tracing::warn!(%error, session = %session_id, event_kind, "session attach event write failed");
                }
                store
                    .get_session(&session_id)?
                    .ok_or_else(|| StackError::SessionNotFound { id: session_id })
            })
            .await?;
        Ok(SessionAttachOutcome {
            record,
            attached_mcp: accepted_names,
            ignored: Vec::new(),
        })
    }

    /// Translate the public `message_id` (always an acp-stack prompt message
    /// id) into the fork point the running adapter reads.
    ///
    /// The contract is the same every way: the fork ends just before the named
    /// prompt. A session cursor the agent announced for the prompt names that point
    /// itself, so it is preferred; the adapter's dialect is the fallback, and the
    /// retry when the agent rejects the cursor.
    async fn resolve_fork_point(
        &self,
        parent_session_id: &str,
        message_id: &str,
        state: &StateHandle,
    ) -> Result<BreakpointFork> {
        let job_parent_session_id = parent_session_id.to_owned();
        let job_message_id = message_id.to_owned();
        let (prompt, cursor_id, preceding) = state
            .read(move |store| {
                let parent_session_id = job_parent_session_id;
                let message_id = job_message_id;
                let prompt = store
                    .get_prompt_by_message_id(&parent_session_id, &message_id)?
                    .ok_or_else(|| StackError::InvalidParam {
                        field: "message_id",
                        reason: format!(
                            "session `{parent_session_id}` has no prompt with message id `{message_id}`"
                        ),
                    })?;
                let cursor_id = store.prompt_cursor_id(&prompt.id)?;
                let preceding = store.preceding_prompt(&parent_session_id, &prompt.id)?;
                Ok((prompt, cursor_id, preceding))
            })
            .await?;
        if !prompt.message_id_acknowledged {
            return Err(StackError::InvalidParam {
                field: "message_id",
                reason: format!("message id `{message_id}` was not acknowledged by the agent"),
            });
        }
        let dialect_point = self
            .dialect_fork_point(parent_session_id, message_id, preceding.as_ref())
            .await;
        let (fork_point, cursor_retry) = match cursor_id {
            Some(cursor_id) => (
                ForkPoint::Cursor(cursor_id),
                Some(CursorRetry {
                    prompt_id: prompt.id,
                    fork_point: dialect_point.ok(),
                }),
            ),
            None => (dialect_point?, None),
        };
        Ok(BreakpointFork {
            fork_point,
            cursor_retry,
            held_through_prompt_id: preceding.map(|preceding| preceding.id),
        })
    }

    /// The fork point the adapter's catalog-declared dialect reads for the prompt
    /// `message_id` names. The AIR adapters keep the point they are given, so they are
    /// handed the anchor from the turn before, which leaves the named prompt and
    /// everything after it out of the fork.
    async fn dialect_fork_point(
        &self,
        parent_session_id: &str,
        message_id: &str,
        preceding: Option<&PrecedingPromptRecord>,
    ) -> Result<ForkPoint> {
        match self.fork_point_dialect().await {
            None => Err(StackError::InvalidParam {
                field: "message_id",
                reason: format!(
                    "this agent announced no session cursor for message id `{message_id}` in session `{parent_session_id}`"
                ),
            }),
            Some(ForkPointDialect::JetbrainsAir) => {
                // The named prompt opens the session, so there is no turn to
                // keep. A fork of nothing is a new session, which the client
                // asks for through `POST /v1/sessions` instead.
                let preceding = preceding.ok_or_else(|| StackError::InvalidParam {
                    field: "message_id",
                    reason: format!(
                        "message id `{message_id}` names the first prompt of session `{parent_session_id}`, and this agent cannot fork at a point with no preceding turn"
                    ),
                })?;
                preceding
                    .agent_message_id
                    .clone()
                    .map(ForkPoint::AirMessageId)
                    .ok_or_else(|| StackError::InvalidParam {
                        field: "message_id",
                        reason: format!(
                            "the turn before message id `{message_id}` produced no agent message this agent can be forked at"
                        ),
                    })
            }
        }
    }

    /// `POST /v1/sessions/{id}/fork`. `ignored` is always empty: provisioning happens at create.
    ///
    /// ACP `session/fork` streams no history, so the child's durable record is
    /// written here from the parent's: the turns the fork holds, cut at the
    /// same prompt the adapter cuts at (see `StateStore::insert_forked_session`).
    ///
    /// `instructions` and `trim` reach only an adapter that advertises them; elsewhere the
    /// fork proceeds without them and the child records the skip. A trim changes only the
    /// context the adapter gives its agent, never the child's durable record.
    #[allow(clippy::too_many_arguments)]
    pub async fn fork_session(
        &self,
        parent_session_id: &str,
        cwd: Option<String>,
        mcp_servers: PartitionedMcpServers,
        workspace_root: &str,
        message_id: Option<String>,
        instructions: Option<String>,
        trim: bool,
        state: &StateHandle,
    ) -> Result<SessionAttachOutcome> {
        let bridge = self.bridge().await?;
        let parent = fetch_open_session(state, parent_session_id).await?;
        let breakpoint_message_id = message_id;
        // Taken before dispatch: a head fork holds the turns settled by the
        // time the adapter is asked, so a turn still in flight, or one
        // submitted while the fork is outstanding, stays with the parent.
        let (fork_point, cursor_retry, held_through_prompt_id) =
            match breakpoint_message_id.as_deref() {
                Some(message_id) => {
                    let breakpoint = self
                        .resolve_fork_point(parent_session_id, message_id, state)
                        .await?;
                    (
                        Some(breakpoint.fork_point),
                        breakpoint.cursor_retry,
                        breakpoint.held_through_prompt_id,
                    )
                }
                None => {
                    let keeps_through_cursor = bridge.capabilities().supports_fork_through_cursor();
                    let job_parent_session_id = parent_session_id.to_owned();
                    let (fork_point, held_through_prompt_id) = state
                        .read(move |store| {
                            head_fork_hold(store, &job_parent_session_id, keeps_through_cursor)
                        })
                        .await?;
                    (fork_point, None, held_through_prompt_id)
                }
            };
        let resolved_cwd = resolve_session_cwd(
            Some(cwd.unwrap_or_else(|| stored_or_workspace_cwd(&parent.cwd, workspace_root))),
            workspace_root,
        )?;
        let parent_agent_session_id = parent.agent_session_id.clone();
        let PartitionedMcpServers { accepted, skipped } =
            bridge.capabilities().partition_mcp_servers(mcp_servers)?;
        let accepted_names = crate::runtime::agent::mcp::server_names(&accepted);
        let instructions_requested = instructions.is_some();
        let delivered_instructions =
            instructions.filter(|_| bridge.capabilities().supports_fork_instructions());
        let instructions_delivered = delivered_instructions.is_some();
        let trim_delivered = trim && bridge.capabilities().supports_fork_trim();
        let extensions = ForkExtensions {
            instructions: delivered_instructions.as_deref(),
            trim: trim_delivered,
        };
        // The held turns have settled, so their trailing notifications are
        // already queued; they must be durable before the parent's log is
        // copied.
        bridge.drain_session_events().await;
        let list_sync_gate = self.list_sync.gate.lock().await;
        let (response, pending_updates) = fork_at(
            &bridge,
            &parent_agent_session_id,
            &resolved_cwd,
            accepted,
            fork_point,
            cursor_retry,
            extensions,
            state,
        )
        .await?;
        let child_agent_session_id = response.session_id.0.to_string();
        let advertised = response.config_options.unwrap_or_default();
        let child_session_id = next_session_id();
        let mut fork_metadata = json!({
            "parent_session_id": parent_session_id,
            "parent_agent_session_id": &parent_agent_session_id,
            "agent_session_id": &child_agent_session_id,
            "strategy": "acp_native",
            "message_id": &breakpoint_message_id,
        });
        if instructions_requested {
            fork_metadata["instructions_delivered"] = json!(instructions_delivered);
        }
        if trim {
            fork_metadata["trimmed"] = json!(trim_delivered);
        }
        let metadata_json = json!({ "fork": fork_metadata }).to_string();
        let record = NewSessionRecord {
            id: child_session_id.clone(),
            agent_id: parent.agent_id.clone(),
            cwd: resolved_cwd,
            title: parent.title.clone(),
            metadata_json,
        };
        let parent_target_id = parent.target_id.clone();
        let parent_session_id = parent_session_id.to_owned();
        // An inherited prompt is named by a dialect, or by its cursor when the adapter
        // declares its cursors valid in a fork.
        let dialect_forks_inherited = self.fork_point_dialect().await.is_some();
        let keeps_cursors = self.fork_keeps_cursors().await;
        // Only the child row insert and its read-back propagate: once the agent
        // confirmed `session/fork`, a failed audit write must not drop the child row.
        let record = state
            .write(move |store| {
                let inserted = store.insert_forked_session(
                    &parent_target_id,
                    child_agent_session_id.clone(),
                    record,
                    &parent_session_id,
                    held_through_prompt_id.as_deref(),
                    dialect_forks_inherited,
                    keeps_cursors,
                )?;
                let payload = json!({
                    "target_id": &parent_target_id,
                    "parent_session_id": &parent_session_id,
                    "parent_agent_session_id": &parent_agent_session_id,
                    "child_session_id": &child_session_id,
                    "child_agent_session_id": &child_agent_session_id,
                    "strategy": "acp_native",
                    "message_id": &breakpoint_message_id,
                    "cwd": &inserted.cwd,
                })
                .to_string();
                if let Err(error) = store.append_session_event(
                    &inserted.id,
                    "info",
                    "session.forked",
                    "session forked",
                    &payload,
                ) {
                    tracing::warn!(%error, session = %inserted.id, "session.forked event write failed");
                }
                if let Err(error) = store.append_session_event(
                    &parent_session_id,
                    "info",
                    "session.fork.created_child",
                    "session fork child created",
                    &payload,
                ) {
                    tracing::warn!(%error, session = %parent_session_id, "session.fork.created_child event write failed");
                }
                if let Err(error) = append_mcp_skipped_event(store, &inserted.id, &skipped) {
                    tracing::warn!(%error, session = %inserted.id, "mcp skipped event write failed");
                }
                let skipped_extensions = [
                    (instructions_requested && !instructions_delivered)
                        .then_some(&FORK_INSTRUCTIONS_SKIP),
                    (trim && !trim_delivered).then_some(&FORK_TRIM_SKIP),
                ];
                for skip in skipped_extensions.into_iter().flatten() {
                    if let Err(error) =
                        append_fork_extension_skipped_event(store, &inserted.id, skip)
                    {
                        tracing::warn!(%error, session = %inserted.id, kind = skip.kind, "fork extension skipped event write failed");
                    }
                }
                if advertised.is_empty() {
                    inherit_config_option_snapshot(store, &parent_session_id, &inserted.id);
                } else {
                    store_advertised_config_options(store, &inserted.id, &advertised);
                }
                store
                    .get_session(&inserted.id)?
                    .ok_or_else(|| StackError::SessionNotFound {
                        id: inserted.id.clone(),
                    })
            })
            .await?;
        drop(list_sync_gate);
        pending_updates.release(&record.id).await;
        Ok(SessionAttachOutcome {
            record,
            attached_mcp: accepted_names,
            ignored: Vec::new(),
        })
    }

    /// `DELETE /v1/sessions/{id}`. Ordering matters: `session/close` goes to the agent first,
    /// and only on success are local prompts cancelled and the row marked closed. The
    /// agent ends the work of the session's subagents with it, so their rows close too;
    /// their ids are returned beside the closed row.
    pub async fn close_session(
        &self,
        session_id: &str,
        state: &StateHandle,
    ) -> Result<(SessionRecord, Vec<String>)> {
        let bridge = self.bridge().await?;
        let record = lookup_client_session(state, session_id)
            .await?
            .ok_or_else(|| StackError::SessionNotFound {
                id: session_id.to_owned(),
            })?;
        let agent_session_id = record.agent_session_id;
        // A session the adapter does not hold, a detached one among them, has nothing to close there.
        if bridge.has_attached_session(&agent_session_id).await {
            bridge
                .close_session(AcpSessionId::new(agent_session_id.clone()))
                .await?;
            // Work that updates queued before the close started lands before the close ends it.
            bridge.drain_session_events().await;
        }
        self.cancel_prompts_for_session(session_id).await;
        let session_id = session_id.to_owned();
        state
            .write(move |store| {
                store.update_session_status(&session_id, SESSION_STATUS_CLOSED)?;
                let closed_subagents = store.close_subagent_sessions(&session_id)?;
                store.lose_tree_background_tasks(&session_id)?;
                store.end_tree_agent_turns(&session_id)?;
                if let Err(error) = store.append_session_event(
                    &session_id,
                    "info",
                    "session.closed",
                    "session closed",
                    &json!({ "agent_session_id": agent_session_id }).to_string(),
                ) {
                    tracing::warn!(%error, session = %session_id, "session.closed event write failed");
                }
                let record = store
                    .get_session(&session_id)?
                    .ok_or_else(|| StackError::SessionNotFound { id: session_id })?;
                Ok((record, closed_subagents))
            })
            .await
    }

    /// `POST /v1/sessions/{id}/detach`. The adapter closes the session as [`Self::close_session`]
    /// has it close, but the row becomes `available` and its subagents keep their rows, so the
    /// next prompt re-attaches. A session the running adapter does not hold sends nothing, and a
    /// detach that changes nothing writes nothing.
    pub async fn detach_session(
        &self,
        session_id: &str,
        state: &StateHandle,
    ) -> Result<(SessionRecord, Vec<String>)> {
        // Held as a submit holds them, so no prompt dispatches between the attach check and the close.
        let _dispatch_guard = self.dispatch_gate.read().await;
        let _session_guard = self.session_locks.lock(session_id).await;
        let agent_session_id = fetch_open_session(state, session_id)
            .await?
            .agent_session_id;
        let held = match self.bridge().await {
            Ok(bridge) => (bridge.has_attached_session(&agent_session_id).await).then_some(bridge),
            // A stopped Agent holds no session.
            Err(StackError::AgentNotRunning) => None,
            Err(error) => return Err(error),
        };
        let closed = held.is_some();
        if let Some(bridge) = held {
            let capabilities = bridge.capabilities();
            // Closing it would leave a session no later prompt can re-attach.
            if !(capabilities.supports_resume_session() || capabilities.supports_load_session()) {
                return Err(StackError::SessionReattachUnsupported {
                    id: session_id.to_owned(),
                });
            }
            bridge
                .close_session(AcpSessionId::new(agent_session_id.clone()))
                .await?;
            // Updates queued before the close land before the subagent state is withdrawn.
            bridge.drain_session_events().await;
        }
        self.cancel_prompts_for_session(session_id).await;
        let session_id = session_id.to_owned();
        state
            .write(move |store| {
                // Only an `active` row demotes, so a close that raced this detach stays closed.
                let demoted = store.demote_active_session(&session_id)?;
                let withdrawn = store.withdraw_subagent_state(&session_id)?;
                // The adapter stops the session's processes as it closes it.
                if closed {
                    store.lose_tree_background_tasks(&session_id)?;
                    store.end_tree_agent_turns(&session_id)?;
                }
                let payload = json!({
                    "reason": SESSION_DETACHED_REASON,
                    "agent_session_id": agent_session_id,
                });
                if (closed || demoted || !withdrawn.is_empty())
                    && let Err(error) = store.append_session_event_with_source(
                        &session_id,
                        "info",
                        EVENT_KIND_SESSION_AVAILABLE,
                        EVENT_SOURCE_SYSTEM,
                        "session available",
                        &payload.to_string(),
                    )
                {
                    tracing::warn!(%error, session = %session_id, "session.available event write failed");
                }
                let subagents = store.subagent_sessions(&session_id)?;
                let record = store
                    .get_session(&session_id)?
                    .ok_or_else(|| StackError::SessionNotFound { id: session_id })?;
                Ok((record, subagents.into_iter().map(|record| record.id).collect()))
            })
            .await
    }

    /// `POST /v1/sessions/{id}/delete`. The local row and its prompts/events are hard-deleted
    /// along with its subagents whatever Agent runs; the Agent-side delete is kept pending
    /// for the owning Agent's next list sync, which re-sends it. An unknown id returns `Ok(None)`.
    pub async fn delete_session(
        &self,
        session_id: &str,
        state: &StateHandle,
        permissions: &PermissionService,
        permission_reason: &str,
    ) -> Result<Option<SessionRecord>> {
        let Some(record) = lookup_client_session(state, session_id).await? else {
            return Ok(None);
        };
        // Only the owning Agent is told: another may answer an unknown id with success.
        let owner = match self.bridge().await {
            Ok(bridge) => (bridge.agent_id() == record.agent_id).then_some(bridge),
            Err(StackError::AgentNotRunning) => None,
            Err(error) => return Err(error),
        };
        // Pending even when confirmed: a sync listed before the delete filters the row out,
        // and the next sync re-sends the idempotent delete and clears it.
        let pending_attempts = match &owner {
            Some(bridge) if bridge.capabilities().supports_delete_session() => {
                match bridge
                    .delete_session(AcpSessionId::new(record.agent_session_id.clone()))
                    .await
                {
                    Ok(()) => 0,
                    Err(error) => {
                        tracing::warn!(
                            error = %crate::error::report(&error),
                            session_id,
                            agent_id = %record.agent_id,
                            "agent session/delete failed; the next list sync retries it"
                        );
                        1
                    }
                }
            }
            _ => 0,
        };
        self.cancel_prompts_for_session(session_id).await;
        // Updates already queued land before the wipe and are deleted with the session,
        // and any subagent they announce is in the tree read below.
        if let Some(bridge) = &owner {
            bridge.drain_session_events().await;
        }
        let root_session_id = session_id.to_owned();
        let subagents = state
            .read(move |store| store.subagent_sessions(&root_session_id))
            .await?;
        let doomed: Vec<&SessionRecord> = std::iter::once(&record).chain(&subagents).collect();
        // Settled before the wipe, so the decision events land in the log the
        // delete removes instead of opening a new one under the deleted id.
        for session in &doomed {
            if let Err(error) = permissions
                .cancel_pending_for_session(&session.id, permission_reason)
                .await
            {
                tracing::warn!(
                    %error,
                    session_id = %session.id,
                    "failed to cancel pending ACP permissions before session delete"
                );
            }
        }
        // A cached id would route later updates for this agent session to the deleted
        // row. Forgotten before the delete so updates in between re-read it, and again
        // after so an entry they cached from the pre-delete row goes too.
        let forget = || async {
            if let Some(bridge) = &owner {
                for session in &doomed {
                    bridge.forget_session(&session.agent_session_id).await;
                }
            }
        };
        forget().await;
        let delete_session_id = session_id.to_owned();
        let deleted = state
            .write(move |store| {
                store.delete_session_with_pending(&delete_session_id, Some(pending_attempts))
            })
            .await;
        forget().await;
        deleted
    }

    /// [`Self::delete_session`] for a session that is still blank (see
    /// `StateStore::blank_session_ids`); any other id returns `Ok(None)` untouched. The locks
    /// are held as a submit holds them, so no prompt row lands between the check and the wipe,
    /// and the Agent is told of the delete only once the check passed.
    pub async fn delete_blank_session(
        &self,
        session_id: &str,
        state: &StateHandle,
        permissions: &PermissionService,
        permission_reason: &str,
    ) -> Result<Option<SessionRecord>> {
        let _dispatch_guard = self.dispatch_gate.read().await;
        let _session_guard = self.session_locks.lock(session_id).await;
        let check_session_id = session_id.to_owned();
        let blank = state
            .read(move |store| store.is_session_blank(&check_session_id))
            .await?;
        if !blank {
            return Ok(None);
        }
        self.delete_session(session_id, state, permissions, permission_reason)
            .await
    }

    /// `POST /v1/sessions/{id}/config-options`. Forwards one `session/set_config_option` and
    /// rewrites the stored snapshot; unlike create-time provisioning, a failure is not softened.
    pub async fn set_session_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: SessionConfigOptionValue,
        state: &StateHandle,
    ) -> Result<Vec<crate::runtime::agent::config_options::SessionConfigOptionSnapshot>> {
        let record = fetch_open_session(state, session_id).await?;
        let bridge = self.bridge().await?;
        let response = bridge
            .set_session_config_option_value(
                AcpSessionId::new(record.agent_session_id.clone()),
                config_id,
                value,
            )
            .await?;
        // Lax adapters return an empty list after a successful set and refresh via
        // `config_option_update` instead; that must not wipe the snapshot.
        let snapshot = (!response.config_options.is_empty()).then(|| {
            let mut snapshot = crate::runtime::agent::config_options::project_config_options(
                &response.config_options,
            );
            snapshot.truncate(crate::state::MAX_SESSION_CONFIG_OPTIONS);
            snapshot
        });
        let options_value = match snapshot.as_ref().map(serde_json::to_value) {
            Some(Ok(options_value)) => Some(options_value),
            Some(Err(error)) => {
                tracing::warn!(%error, session = %session_id, "config-option snapshot serialize failed");
                None
            }
            None => None,
        };
        let session_id = session_id.to_owned();
        let event_payload = json!({ "config_id": config_id }).to_string();
        state
            .write(move |store| {
                store.append_session_event(
                    &session_id,
                    "info",
                    "session.config_option_set",
                    "session config option set",
                    &event_payload,
                )?;
                if let Some(options_value) = options_value
                    && let Err(error) =
                        store.replace_session_config_options(&session_id, options_value)
                {
                    tracing::warn!(%error, session = %session_id, "config-option snapshot write failed");
                }
                Ok(())
            })
            .await?;
        Ok(snapshot.unwrap_or_default())
    }
}

/// Store the config options the agent advertised for a session it just opened, as the snapshot
/// `GET /v1/sessions/{id}/config-options` answers from. The session row already stands, so a
/// failed write is logged.
fn store_advertised_config_options(
    store: &StateStore,
    session_id: &str,
    advertised: &[SessionConfigOption],
) {
    let mut snapshot = crate::runtime::agent::config_options::project_config_options(advertised);
    if snapshot.len() > crate::state::MAX_SESSION_CONFIG_OPTIONS {
        tracing::warn!(
            session = %session_id,
            advertised = advertised.len(),
            stored = crate::state::MAX_SESSION_CONFIG_OPTIONS,
            "agent advertised more config options than the stored cap; list truncated"
        );
        snapshot.truncate(crate::state::MAX_SESSION_CONFIG_OPTIONS);
    }
    match serde_json::to_value(&snapshot) {
        Ok(value) => {
            if let Err(error) = store.replace_session_config_options(session_id, value) {
                tracing::warn!(%error, session = %session_id, "config-option snapshot write failed");
            }
        }
        Err(error) => {
            tracing::warn!(%error, session = %session_id, "config-option snapshot serialize failed");
        }
    }
}

/// Give a fork child its parent's stored config-option snapshot, for an adapter that answers
/// `session/fork` without the list. The child row already stands, so a failure is logged.
fn inherit_config_option_snapshot(
    store: &StateStore,
    parent_session_id: &str,
    child_session_id: &str,
) {
    let parent = match store.get_session(parent_session_id) {
        Ok(Some(parent)) => parent,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, session = %child_session_id, "fork parent read for its config-option snapshot failed");
            return;
        }
    };
    let metadata: Value = match serde_json::from_str(&parent.metadata_json) {
        Ok(metadata) => metadata,
        Err(error) => {
            tracing::warn!(%error, session = %parent_session_id, "fork parent metadata is not JSON; config-option snapshot not inherited");
            return;
        }
    };
    let Some(inherited) = metadata.get(crate::state::SESSION_METADATA_CONFIG_OPTIONS) else {
        return;
    };
    if let Err(error) = store.replace_session_config_options(child_session_id, inherited.clone()) {
        tracing::warn!(%error, session = %child_session_id, "inherited config-option snapshot write failed");
    }
}

/// A breakpoint resolved for the running adapter.
struct BreakpointFork {
    fork_point: ForkPoint,
    /// Set when `fork_point` is a session cursor.
    cursor_retry: Option<CursorRetry>,
    /// The parent's last prompt the fork holds: the one before the named
    /// prompt, `None` when the named prompt opens the session.
    held_through_prompt_id: Option<String>,
}

/// The fork point and held-through prompt of a head fork: the newest settled prompt, and
/// its recorded cursor as the point to keep through when `keeps_through_cursor` and the
/// prompt has one. Otherwise the adapter picks its own cut.
fn head_fork_hold(
    store: &StateStore,
    parent_session_id: &str,
    keeps_through_cursor: bool,
) -> Result<(Option<ForkPoint>, Option<String>)> {
    let Some(held_through_prompt_id) = store.newest_settled_prompt_id(parent_session_id)? else {
        return Ok((None, None));
    };
    let fork_point = if keeps_through_cursor {
        store
            .prompt_cursor_id(&held_through_prompt_id)?
            .map(ForkPoint::ThroughCursor)
    } else {
        None
    };
    Ok((fork_point, Some(held_through_prompt_id)))
}

/// What a cursor fork falls back to when the agent rejects the cursor.
struct CursorRetry {
    /// The prompt row holding the cursor.
    prompt_id: String,
    /// The dialect's point for the same prompt, `None` when the dialect cannot name one.
    fork_point: Option<ForkPoint>,
}

/// `session/fork` at `fork_point`. An agent that rejects a cursor as invalid params no
/// longer holds it, so the fork is retried once at the dialect's point, and the stored
/// cursor is dropped only once that retry succeeds. Both attempts carry `extensions`.
#[allow(clippy::too_many_arguments)]
async fn fork_at(
    bridge: &AcpBridge,
    parent_agent_session_id: &str,
    cwd: &str,
    mcp_servers: Vec<McpServer>,
    fork_point: Option<ForkPoint>,
    cursor_retry: Option<CursorRetry>,
    extensions: ForkExtensions<'_>,
    state: &StateHandle,
) -> Result<(ForkSessionResponse, PendingSessionUpdates)> {
    let fork = |fork_point, mcp_servers| {
        bridge.fork_session(
            AcpSessionId::new(parent_agent_session_id.to_owned()),
            PathBuf::from(cwd),
            mcp_servers,
            fork_point,
            extensions,
        )
    };
    let error = match fork(fork_point, mcp_servers.clone()).await {
        Ok(forked) => return Ok(forked),
        Err(error) => error,
    };
    let Some(CursorRetry {
        prompt_id,
        fork_point: Some(retry_point),
    }) = cursor_retry
    else {
        return Err(error);
    };
    if !is_invalid_params(&error) {
        return Err(error);
    }
    tracing::warn!(
        error = %crate::error::report(&error),
        prompt_id,
        "agent rejected the session cursor for a breakpoint fork; retrying at the adapter's fork point"
    );
    let forked = match fork(Some(retry_point), mcp_servers).await {
        Ok(forked) => forked,
        Err(retry_error) => {
            tracing::warn!(
                error = %crate::error::report(&retry_error),
                prompt_id,
                "breakpoint fork retry at the adapter's fork point failed"
            );
            return Err(error);
        }
    };
    let stale_prompt_id = prompt_id.clone();
    if let Err(clear_error) = state
        .write(move |store| store.set_prompt_cursor_id(&stale_prompt_id, None))
        .await
    {
        tracing::warn!(
            error = %crate::error::report(&clear_error),
            prompt_id,
            "failed to drop the session cursor the agent rejected"
        );
    }
    Ok(forked)
}

/// The code an agent answers an unknown `cursorId` with.
fn is_invalid_params(error: &StackError) -> bool {
    matches!(
        error,
        StackError::AgentRequestFailed { context, .. }
            if context.acp_error.as_ref().is_some_and(|detail| {
                ErrorCode::from(detail.code) == ErrorCode::INVALID_PARAMS
            })
    )
}

/// Which ACP method [`AgentSupervisor::attach_session`] sends for an existing session.
#[derive(Clone, Copy)]
pub(super) enum SessionAttachKind {
    Load,
    Resume,
}

impl SessionAttachKind {
    pub(super) fn acp_method(self) -> &'static str {
        match self {
            Self::Load => "session/load",
            Self::Resume => "session/resume",
        }
    }
}

/// Fetch a session row the client may drive, refusing a subagent session: it belongs
/// to the agent that announced it.
pub(super) async fn lookup_client_session(
    state: &StateHandle,
    session_id: &str,
) -> Result<Option<SessionRecord>> {
    let lookup_session_id = session_id.to_owned();
    let (record, subagent) = state
        .read(move |store| {
            Ok((
                store.get_session(&lookup_session_id)?,
                store.get_subagent(&lookup_session_id)?,
            ))
        })
        .await?;
    if subagent.is_some() {
        return Err(StackError::SubagentSessionRestricted {
            id: session_id.to_owned(),
        });
    }
    Ok(record)
}

/// [`lookup_client_session`] that also refuses unknown and closed sessions, before any
/// bridge call is made.
pub(super) async fn fetch_open_session(
    state: &StateHandle,
    session_id: &str,
) -> Result<SessionRecord> {
    let record = lookup_client_session(state, session_id)
        .await?
        .ok_or_else(|| StackError::SessionNotFound {
            id: session_id.to_owned(),
        })?;
    reject_closed_session(&record)?;
    Ok(record)
}

/// Apply one resolved session config option to a freshly created session. Only an
/// `AgentConfigProvision` lookup failure is softened into `ignored`; a failed RPC still errors.
#[allow(clippy::too_many_arguments)]
async fn provision_session_option(
    bridge: &AcpBridge,
    session_id: &AcpSessionId,
    advertised: Option<&[SessionConfigOption]>,
    lookup: Result<String>,
    value: &str,
    feature: &'static str,
    capability: &'static str,
    ignored: &mut Vec<IgnoredFeature>,
) -> Result<Option<Vec<SessionConfigOption>>> {
    provision_session_option_value(
        bridge,
        session_id,
        advertised,
        lookup,
        SessionConfigOptionValue::ValueId {
            value: SessionConfigValueId::new(value.to_owned()),
        },
        value.to_owned(),
        feature,
        capability,
        None,
        ignored,
    )
    .await
}

/// Resolve one `[agent.config_options]` entry against the advertised list; every miss shape
/// is an `AgentConfigProvision` error, which the provisioning path softens into `ignored`.
fn resolve_generic_config_option(
    advertised: Option<&[SessionConfigOption]>,
    option_id: &str,
    configured: &crate::config::AgentConfigOptionValue,
) -> Result<String> {
    use agent_client_protocol::v1::schema::SessionConfigKind;

    let provision_error = |reason: String| StackError::AgentConfigProvision {
        path: std::path::PathBuf::from("ACP session config options"),
        reason,
    };
    let option = advertised
        .unwrap_or_default()
        .iter()
        .find(|option| option.id.0.as_ref() == option_id)
        .ok_or_else(|| {
            provision_error(format!(
                "agent did not advertise config option `{option_id}`"
            ))
        })?;
    match (configured, &option.kind) {
        (crate::config::AgentConfigOptionValue::Bool(_), SessionConfigKind::Boolean(_)) => {
            Ok(option_id.to_owned())
        }
        (crate::config::AgentConfigOptionValue::Text(text), SessionConfigKind::Select(_)) => {
            if crate::runtime::agent::acp_codec::session_config_option_contains_value(option, text)
            {
                Ok(option_id.to_owned())
            } else {
                Err(provision_error(format!(
                    "agent did not advertise `{text}` as a value of config option `{option_id}`"
                )))
            }
        }
        (configured, kind) => Err(provision_error(format!(
            "config option `{option_id}` is configured as {} but advertised as {}",
            match configured {
                crate::config::AgentConfigOptionValue::Bool(_) => "a boolean",
                crate::config::AgentConfigOptionValue::Text(_) => "a select value",
            },
            match kind {
                SessionConfigKind::Boolean(_) => "a boolean option",
                SessionConfigKind::Select(_) => "a select option",
                _ => "an unsupported option kind",
            },
        ))),
    }
}

/// Kind-generic twin of `provision_session_option`, shared with the `[agent.config_options]` map.
/// A value `advertised` already reports as current is not set again.
#[allow(clippy::too_many_arguments)]
async fn provision_session_option_value(
    bridge: &AcpBridge,
    session_id: &AcpSessionId,
    advertised: Option<&[SessionConfigOption]>,
    lookup: Result<String>,
    value: SessionConfigOptionValue,
    display_value: String,
    feature: &'static str,
    capability: &'static str,
    option_id: Option<String>,
    ignored: &mut Vec<IgnoredFeature>,
) -> Result<Option<Vec<SessionConfigOption>>> {
    match lookup {
        Ok(config_id) => {
            if session_config_option_is_current(advertised, &config_id, &value) {
                tracing::debug!(
                    config_id,
                    value = %display_value,
                    "session/new already reports the configured value; skipping session/set_config_option"
                );
                return Ok(None);
            }
            let response = bridge
                .set_session_config_option_value(session_id.clone(), &config_id, value)
                .await?;
            // Lax adapters answer with an empty list and carry the refreshed state only in a
            // `config_option_update`; that must not become the snapshot.
            Ok((!response.config_options.is_empty()).then_some(response.config_options))
        }
        Err(StackError::AgentConfigProvision { reason, .. }) => {
            ignored.push(IgnoredFeature {
                feature,
                value: display_value,
                capability,
                reason,
                option_id,
            });
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "sess_parent";

    fn settle_prompt(store: &StateStore, prompt_id: &str, status: PromptStatus) {
        store
            .insert_prompt(NewPromptRecord {
                id: prompt_id.to_owned(),
                session_id: PARENT.to_owned(),
                prompt_json: r#"[{"type":"text","text":"turn"}]"#.to_owned(),
            })
            .expect("prompt inserted");
        store
            .update_prompt_status(prompt_id, status, None, None, None, None, None)
            .expect("prompt settled");
    }

    #[test]
    fn a_head_fork_keeps_through_the_cursor_of_its_held_prompt_only() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
        store.migrate().expect("migrate");
        store
            .insert_session(NewSessionRecord {
                id: PARENT.to_owned(),
                agent_id: "fake".to_owned(),
                cwd: "/tmp/sess_parent".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            })
            .expect("session inserted");
        assert_eq!(
            head_fork_hold(&store, PARENT, true).expect("hold"),
            (None, None)
        );

        settle_prompt(&store, "prm_1", PromptStatus::Completed);
        store
            .set_prompt_cursor_id("prm_1", Some("cursor_prompt_1"))
            .expect("cursor recorded");
        assert_eq!(
            head_fork_hold(&store, PARENT, true).expect("hold"),
            (
                Some(ForkPoint::ThroughCursor("cursor_prompt_1".to_owned())),
                Some("prm_1".to_owned())
            )
        );
        assert_eq!(
            head_fork_hold(&store, PARENT, false).expect("hold"),
            (None, Some("prm_1".to_owned()))
        );

        // The agent may still be running a stalled turn, so it stays with the parent.
        settle_prompt(&store, "prm_2", PromptStatus::Stalled);
        assert_eq!(
            head_fork_hold(&store, PARENT, true).expect("hold"),
            (
                Some(ForkPoint::ThroughCursor("cursor_prompt_1".to_owned())),
                Some("prm_1".to_owned())
            )
        );

        // A turn settled after it is held, the stalled one with it.
        settle_prompt(&store, "prm_3", PromptStatus::Completed);
        store
            .set_prompt_cursor_id("prm_3", Some("cursor_prompt_3"))
            .expect("cursor recorded");
        assert_eq!(
            head_fork_hold(&store, PARENT, true).expect("hold"),
            (
                Some(ForkPoint::ThroughCursor("cursor_prompt_3".to_owned())),
                Some("prm_3".to_owned())
            )
        );
    }
}
