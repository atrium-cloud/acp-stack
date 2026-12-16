use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use super::super::core::AgentTargetRuntime;
use super::super::core::AppState;
use super::agent::{ensure_agent_started, open_mcp_servers};
use super::logs::{LogEventJson, MAX_LOGS_LIMIT, default_logs_limit};
use crate::envelope::ApiSuccess;
use crate::error::{Result, StackError};
use crate::runtime::agent::model_catalog::selected_agent_model;
use crate::runtime::agent::session_changes::SessionChangesSnapshot;
use crate::runtime::agent::supervisor::parse_prompt_blocks;
use crate::runtime::agent::supervisor::{SessionListSyncResult, resolve_session_cwd};
use crate::state::{
    BackgroundTaskRecord, DEFAULT_SESSION_ACTIVITY_THRESHOLD, DEFAULT_SESSION_STATUS_WINDOW,
    MAX_SESSION_STATUS_WINDOW_SECS, MIN_SESSION_STATUS_WINDOW_SECS, PlanProgress, PromptRecord,
    RunningWorkRecord, SESSION_METADATA_AVAILABLE_COMMANDS,
    SESSION_METADATA_AVAILABLE_COMMANDS_UPDATED_AT, SESSION_STATUS_ACTIVE, SESSION_STATUS_CLOSED,
    SessionAvailableCommand, SessionEventCursor, SessionRecord, SessionStatusRecord, SessionTree,
    SessionUpdateBounds, SubagentRecord, SubagentStatusRecord,
};

pub(crate) mod commands;
pub(crate) mod config_options;
pub(crate) mod events;
pub(crate) mod lifecycle;
pub(crate) mod list;
pub(crate) mod native_file;
pub(crate) mod prompts;
pub(crate) mod status;
pub(crate) mod teardown;

// Router wiring imports handlers as `sessions::<handler>`; re-export them so
// the submodule split is invisible to callers.
pub(crate) use commands::{sessions_commands_handler, sessions_commands_run_handler};
pub(crate) use config_options::{
    sessions_config_options_handler, sessions_config_options_set_handler,
};
pub(crate) use events::{
    sessions_annotation_handler, sessions_changes_handler, sessions_events_handler,
    sessions_snapshot_handler,
};
pub(crate) use lifecycle::{
    sessions_create_handler, sessions_fork_handler, sessions_get_handler, sessions_load_handler,
    sessions_resume_handler,
};
pub(crate) use list::{sessions_change_feed_handler, sessions_list_handler};
pub(crate) use native_file::{
    sessions_native_file_get_handler, sessions_native_file_import_handler,
};
pub(crate) use prompts::{sessions_prompt_handler, sessions_prompt_status_handler};
pub(crate) use status::sessions_status_handler;
pub(crate) use teardown::{
    sessions_cancel_handler, sessions_close_handler, sessions_delete_handler,
    sessions_detach_handler,
};

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionResponse {
    id: String,
    target_id: String,
    agent_session_id: String,
    created_at: String,
    updated_at: String,
    #[schemars(extend("enum" = ["active", "available", "closed"]))]
    status: String,
    agent_id: String,
    cwd: String,
    title: Option<String>,
    metadata_json: String,
    /// Position of the session's latest change in
    /// `GET /v1/sessions/-/changes`.
    change_seq: u64,
    /// `seq` of the session's newest event, `0` when it has none.
    event_seq: u64,
    /// Configured features (mode, model) the agent's advertised capabilities
    /// could not honor; the session proceeded on agent defaults. Omitted when
    /// nothing was ignored, so list/read responses are unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ignored: Vec<crate::runtime::agent::acp_bridge::IgnoredFeature>,
    /// Set for a subagent session: an agent-created child of another session.
    subagent: Option<SubagentResponse>,
    /// Whether the session is blank: created through `session/new` and never prompted.
    /// A session the ACP session-list sync imported, a fork, and a subagent are never blank.
    blank: bool,
    /// This session's own background tasks, newest first, at most 50.
    background_tasks: Vec<BackgroundTaskResponse>,
    /// The latest plan the agent reported for this session; `null` until a plan arrives and
    /// after a plan without entries.
    plan_progress: Option<PlanProgressResponse>,
}

/// A plan's entries counted by status; entries neither completed nor in progress are pending.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct PlanProgressResponse {
    total: u32,
    completed: u32,
    in_progress: u32,
}

impl From<PlanProgress> for PlanProgressResponse {
    fn from(progress: PlanProgress) -> Self {
        Self {
            total: progress.total,
            completed: progress.completed,
            in_progress: progress.in_progress,
        }
    }
}

/// A shell call the agent moved to the background, seen live.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct BackgroundTaskResponse {
    /// The call's ACP tool call id, also its terminal id.
    tool_call_id: String,
    title: Option<String>,
    cwd: Option<String>,
    /// `running` until the process exits (`exited`), or until the agent process or the
    /// session that held it ends (`lost`).
    #[schemars(extend("enum" = ["running", "exited", "lost"]))]
    state: String,
    /// Set once `exited`; `null` for a killed process or an unknown exit.
    exit_code: Option<i64>,
    started_at: String,
    ended_at: Option<String>,
}

impl From<BackgroundTaskRecord> for BackgroundTaskResponse {
    fn from(record: BackgroundTaskRecord) -> Self {
        Self {
            tool_call_id: record.tool_call_id,
            title: record.title,
            cwd: record.cwd,
            state: record.state,
            exit_code: record.exit_code,
            started_at: record.started_at,
            ended_at: record.ended_at,
        }
    }
}

/// A subagent session's place in its tree and the agent's latest report on it.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SubagentResponse {
    parent_session_id: String,
    root_session_id: String,
    title: Option<String>,
    description: Option<String>,
    /// The ACP work state the agent last reported, verbatim: `{ "state": "running" }`,
    /// `{ "state": "idle", "stopReason": ... }`, `requires_action`, or `unknown`.
    state: Option<serde_json::Value>,
    /// Whether the live agent connection reported `state`. Agent restarts and session
    /// loads clear it until the agent reports again.
    state_current: bool,
    /// Whether the agent lets the client cancel this subagent's current work.
    can_cancel: bool,
}

impl From<SubagentRecord> for SubagentResponse {
    fn from(record: SubagentRecord) -> Self {
        let state = record.state_json.as_deref().and_then(|state_json| {
            serde_json::from_str(state_json)
                .inspect_err(|err| {
                    tracing::warn!(error = %err, session_id = %record.session_id, "stored subagent state is not JSON");
                })
                .ok()
        });
        Self {
            parent_session_id: record.parent_session_id,
            root_session_id: record.root_session_id,
            title: record.title,
            description: record.description,
            state,
            state_current: record.state_current,
            can_cancel: record.cancel_granted,
        }
    }
}

impl SessionResponse {
    fn new(record: SessionRecord, blank: bool) -> Self {
        Self {
            id: record.id,
            target_id: record.target_id,
            agent_session_id: record.agent_session_id,
            created_at: record.created_at,
            updated_at: record.updated_at,
            status: record.status,
            agent_id: record.agent_id,
            cwd: record.cwd,
            title: record.title,
            metadata_json: record.metadata_json,
            change_seq: record.change_seq,
            event_seq: record.event_seq,
            ignored: Vec::new(),
            subagent: None,
            blank,
            background_tasks: Vec::new(),
            plan_progress: record.plan_progress.map(PlanProgressResponse::from),
        }
    }

    fn attached(
        outcome: crate::runtime::agent::supervisor::SessionAttachOutcome,
        blank: bool,
    ) -> Self {
        let mut response = Self::new(outcome.record, blank);
        response.ignored = outcome.ignored;
        response
    }

    fn with_subagent(mut self, subagent: Option<SubagentRecord>) -> Self {
        self.subagent = subagent.map(SubagentResponse::from);
        self
    }

    fn with_background_tasks(mut self, tasks: Vec<BackgroundTaskRecord>) -> Self {
        self.background_tasks = tasks
            .into_iter()
            .map(BackgroundTaskResponse::from)
            .collect();
        self
    }
}

/// The sessions a list or status read covers: one parent's direct subagents, every session
/// with `include_subagents`, or else the roots.
fn requested_session_tree(
    parent_session_id: Option<&str>,
    include_subagents: bool,
) -> Result<SessionTree<'_>> {
    match (parent_session_id, include_subagents) {
        (Some(_), true) => Err(StackError::InvalidParam {
            field: "include_subagents",
            reason: "include_subagents reads every session and cannot narrow to parent_session_id"
                .to_owned(),
        }),
        (Some(parent_session_id), false) => Ok(SessionTree::ChildrenOf(parent_session_id)),
        (None, true) => Ok(SessionTree::All),
        (None, false) => Ok(SessionTree::Roots),
    }
}

/// Whether one session is blank, and its background tasks, for the routes that return a
/// single session row.
async fn session_row_details(
    state: &AppState,
    session_id: &str,
) -> Result<(bool, Vec<BackgroundTaskRecord>)> {
    let session_id = session_id.to_owned();
    state
        .state
        .read(move |store| {
            Ok((
                store.is_session_blank(&session_id)?,
                store.session_background_tasks(&session_id)?,
            ))
        })
        .await
}

/// Wire shape of one agent-advertised slash command (compact projection of
/// the ACP `AvailableCommand`; names carry no leading slash).
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AvailableCommandResponse {
    name: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_hint: Option<String>,
}

impl From<SessionAvailableCommand> for AvailableCommandResponse {
    fn from(command: SessionAvailableCommand) -> Self {
        Self {
            name: command.name,
            description: command.description,
            input_hint: command.input_hint,
        }
    }
}

pub(crate) struct StoredAvailableCommands {
    pub(crate) commands: Vec<SessionAvailableCommand>,
    pub(crate) updated_at: Option<String>,
}

/// Read the last agent-advertised command list off a session's metadata.
/// `None` means no list was ever stored; a malformed value degrades to `None`
/// with a warning instead of failing the caller, because the reading routes
/// must not break when one agent wrote an unexpected payload.
pub(crate) fn stored_available_commands(metadata_json: &str) -> Option<StoredAvailableCommands> {
    let metadata = match serde_json::from_str::<serde_json::Value>(metadata_json) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(error = %err, "session metadata_json is not valid JSON");
            return None;
        }
    };
    let commands = metadata.get(SESSION_METADATA_AVAILABLE_COMMANDS)?;
    let commands = match serde_json::from_value::<Vec<SessionAvailableCommand>>(commands.clone()) {
        Ok(commands) => commands,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "stored session available_commands has an unexpected shape"
            );
            return None;
        }
    };
    let updated_at = metadata
        .get(SESSION_METADATA_AVAILABLE_COMMANDS_UPDATED_AT)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some(StoredAvailableCommands {
        commands,
        updated_at,
    })
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsTargetParams {
    #[serde(default, alias = "target")]
    target_id: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct PromptStatusResponse {
    id: String,
    session_id: String,
    created_at: String,
    updated_at: String,
    #[schemars(extend("enum" = ["pending", "running", "completed", "errored", "cancelled", "stalled"]))]
    status: String,
    stop_reason: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
    message_id: Option<String>,
    message_id_acknowledged: bool,
}

impl From<PromptRecord> for PromptStatusResponse {
    fn from(r: PromptRecord) -> Self {
        Self {
            id: r.id,
            session_id: r.session_id,
            created_at: r.created_at,
            updated_at: r.updated_at,
            status: r.status,
            stop_reason: r.stop_reason,
            error_code: r.error_code,
            error_message: r.error_message,
            message_id: r.message_id,
            message_id_acknowledged: r.message_id_acknowledged,
        }
    }
}

/// Look up a session's stored `target_id`, rejecting a mismatched
/// caller-asserted target. Shared by both the gated (driving) and wind-down
/// (terminal) resolvers below.
async fn resolved_stored_target_id(
    state: &AppState,
    session_id: &str,
    asserted_target_id: Option<&str>,
) -> Result<String> {
    let lookup_session_id = session_id.to_owned();
    let stored_target_id = state
        .state
        .read(move |store| Ok(store.require_live_session(&lookup_session_id)?.target_id))
        .await?;
    if let Some(asserted) = asserted_target_id
        && asserted != stored_target_id
    {
        return Err(StackError::InvalidParam {
            field: "target",
            reason: format!(
                "session `{session_id}` belongs to target `{stored_target_id}`, not `{asserted}`"
            ),
        });
    }
    Ok(stored_target_id)
}

/// Resolve the supervisor for a driving op (prompt/load/resume/fork) against
/// an existing session. Honors Array-mode gating: a non-primary target is only
/// reachable while Array mode is enabled.
async fn target_for_existing_session(
    state: &AppState,
    session_id: &str,
    asserted_target_id: Option<&str>,
) -> Result<AgentTargetRuntime> {
    let stored_target_id = resolved_stored_target_id(state, session_id, asserted_target_id).await?;
    state.session_agent_target(Some(&stored_target_id)).await
}

/// Resolve the supervisor for a terminal wind-down op (cancel/close) against an
/// existing session. Reaches the stored target even when Array mode is off, so
/// an operator can always close or cancel a session that was opened against a
/// non-primary target before `acps array off`.
async fn target_for_session_wind_down(
    state: &AppState,
    session_id: &str,
    asserted_target_id: Option<&str>,
) -> Result<AgentTargetRuntime> {
    let stored_target_id = resolved_stored_target_id(state, session_id, asserted_target_id).await?;
    state.existing_session_target(&stored_target_id).await
}
