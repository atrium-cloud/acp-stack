//! Sessions, prompts, and session-scoped event persistence.

use crate::error::{Result, StackError};
use chrono::{SecondsFormat, Utc};
use rusqlite::{OptionalExtension, params};

use super::core::StateStore;
use super::events::{
    EVENT_COLUMNS, EVENT_SOURCE_ACP, EVENT_SOURCE_API, EVENT_SOURCE_SYSTEM, Event,
    insert_unscoped_event_row, row_to_event,
};
use super::ids::{current_timestamp, next_event_id, next_prompt_id, next_session_id};
use super::records::{LogOrder, SessionFilter, SessionTree};
use super::rows::{sequence_column, sequence_param, validate_json_payload};
use super::sink_outbox;

mod agent_turns;
mod background_tasks;
mod changes;
mod events;
mod fork;
mod plan_progress;
mod prompts;
mod queries;
mod subagents;

pub use agent_turns::AgentTurnChange;
pub use background_tasks::{BackgroundTaskChange, BackgroundTaskRecord};
pub use changes::{SessionChangeRecord, SessionChangesPage};
pub use events::SessionEventCursor;
pub use subagents::{
    FieldPatch, SubagentApplied, SubagentPatch, SubagentRecord, SubagentRejection,
};

pub(super) use changes::bump_session_change;
use changes::{clear_session_tombstone, insert_session_tombstone, next_change_seq};

pub const SESSION_STATUS_ACTIVE: &str = "active";
pub const SESSION_STATUS_AVAILABLE: &str = "available";
pub const SESSION_STATUS_CLOSED: &str = "closed";
/// How long a deleted session's tombstone stays in the change feed. A feed
/// reader further behind than this no longer sees the deletion.
pub const SESSION_TOMBSTONE_RETENTION: std::time::Duration =
    std::time::Duration::from_secs(30 * 24 * 60 * 60);
/// Operator-facing activity threshold used by the compact session status view.
pub const DEFAULT_SESSION_ACTIVITY_THRESHOLD: &str = "15m";
/// Default rolling window for the multi-session turn status view.
pub const DEFAULT_SESSION_STATUS_WINDOW: &str = "8h";
/// Shorter windows are too noisy for human session monitoring.
pub const MIN_SESSION_STATUS_WINDOW_SECS: i64 = 60;
/// Keep status queries bounded while still allowing long workday views.
pub const MAX_SESSION_STATUS_WINDOW_SECS: i64 = 999 * 60 * 60;
/// Operator-view actor labels; these are not ACP protocol values.
pub const SESSION_ACTIVITY_ACTOR_AGENT: &str = "agent";
pub const SESSION_ACTIVITY_ACTOR_USER: &str = "user";

/// The prompt's inference endpoint returned an HTTP error (5xx, 429, etc.).
pub const EVENT_KIND_PROMPT_INFERENCE_FAILED: &str = "prompt.inference_failed";
/// The prompt was forced to `stalled` past the inactivity threshold.
pub const EVENT_KIND_PROMPT_STALLED: &str = "prompt.stalled";
/// The agent's own result for a turn replaced the sweeper's `stalled` verdict.
pub const EVENT_KIND_PROMPT_STALL_RESOLVED: &str = "prompt.stall_resolved";
/// The prompt reached terminal `errored` for a non-inference reason.
pub const EVENT_KIND_PROMPT_ERRORED: &str = "prompt.errored";
/// The agent's `PromptResponse` for a settled turn carried token usage.
pub const EVENT_KIND_PROMPT_USAGE_REPORTED: &str = "prompt.usage_reported";
/// The prompt row took its terminal status; the last event of every settled turn.
pub const EVENT_KIND_PROMPT_SETTLED: &str = "prompt.settled";
pub const PROMPT_SETTLED_EVENT_MESSAGE: &str = "prompt settled";
/// MCP servers were dropped because the agent does not advertise their transport.
pub const EVENT_KIND_MCP_SESSION_SKIPPED: &str = "mcp.session_skipped";
/// A fork child's instructions were left out because the agent does not advertise
/// `_meta.acpStack.forkInstructions`.
pub const EVENT_KIND_SESSION_FORK_INSTRUCTIONS_SKIPPED: &str = "session.fork.instructions_skipped";
/// A fork child's context was left untrimmed because the agent does not advertise
/// `_meta.acpStack.forkTrim`.
pub const EVENT_KIND_SESSION_FORK_TRIM_SKIPPED: &str = "session.fork.trim_skipped";
/// A configured mode or model was ignored because the agent lacks the capability.
pub const EVENT_KIND_SESSION_CAPABILITY_IGNORED: &str = "session.capability_ignored";
/// The runtime created the session through ACP `session/new`; written only by that path.
pub const EVENT_KIND_SESSION_CREATED: &str = "session.created";
/// The session was demoted from `active` to `available`; payload names the reason.
pub const EVENT_KIND_SESSION_AVAILABLE: &str = "session.available";
/// The agent honored a `session/cancel`; the turn it interrupted ends here.
pub const EVENT_KIND_SESSION_CANCEL_REQUESTED: &str = "session.cancel_requested";
/// An ACP `session/list` sync inserted or changed stored session rows.
pub const EVENT_KIND_SESSION_LIST_SYNCED: &str = "session.list_synced";
/// The agent announced a subagent session on this parent; payload maps the
/// agent's id for the child to its local session id and names the tree's root.
pub const EVENT_KIND_SESSION_SUBAGENT_ANNOUNCED: &str = "session.subagent_announced";
/// Permission decisions; an ACP-source decision is scoped to the session that
/// raised the request.
pub const EVENT_KIND_PERMISSION_APPROVED: &str = "permission.approved";
pub const EVENT_KIND_PERMISSION_DENIED: &str = "permission.denied";
pub const EVENT_KIND_PERMISSION_CANCELLED: &str = "permission.cancelled";
pub const EVENT_KIND_PERMISSION_EXPIRED: &str = "permission.expired";
/// An ACP client terminal reached a terminal state; payload joins the tool
/// call's `terminalId` to its `commands` row and carries the run's verdict.
pub const EVENT_KIND_TERMINAL_FINISHED: &str = "terminal.finished";
/// Verbatim ACP `session/update` notification. Agent-streamed rows carry source
/// `acp`; the accepted user prompt is recorded under the same kind with source
/// `system`, since it originates on this side of the protocol.
pub const EVENT_KIND_SESSION_UPDATE: &str = "session.update";
/// A structured note a local tool appended to the turn in flight through
/// `POST /v1/sessions/-/annotations`; payload is `{ "kind", "data" }`.
pub const EVENT_KIND_SESSION_ANNOTATION: &str = "session.annotation";
pub const SESSION_ANNOTATION_EVENT_MESSAGE: &str = "session annotation";
/// Bounds on an annotation's dotted `kind` and its serialized `data` object.
pub const MAX_SESSION_ANNOTATION_KIND_BYTES: usize = 64;
pub const MAX_SESSION_ANNOTATION_DATA_BYTES: usize = 16 * 1024;
/// An annotation `kind` has at least this many dotted segments.
const MIN_SESSION_ANNOTATION_KIND_SEGMENTS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: String,
    pub target_id: String,
    pub agent_session_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: String,
    pub agent_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub metadata_json: String,
    /// Position of the session's latest change in the change feed.
    pub change_seq: u64,
    /// `seq` of the session's newest event, `0` when it has none.
    pub event_seq: u64,
    pub plan_progress: Option<PlanProgress>,
}

/// The latest plan a session's agent reported, counted by entry status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanProgress {
    pub total: u32,
    pub completed: u32,
    pub in_progress: u32,
}

/// Column list every `row_to_session` query selects from `sessions`, in
/// mapper order.
const SESSION_COLUMNS: &str = "id, target_id, agent_session_id, created_at, updated_at, status, \
     agent_id, cwd, title, metadata_json, change_seq, \
     (SELECT COALESCE(MAX(e.seq), 0) FROM events e WHERE e.session_id = sessions.id), \
     plan_total, plan_completed, plan_in_progress";

/// Metadata key holding the latest agent-advertised slash-command list.
pub const SESSION_METADATA_AVAILABLE_COMMANDS: &str = "available_commands";
/// Companion timestamp key so consumers can reason about staleness of the list.
pub const SESSION_METADATA_AVAILABLE_COMMANDS_UPDATED_AT: &str = "available_commands_updated_at";
/// Bound on the stored command list so a pathological agent cannot grow a
/// session row without limit; the raw notification stays durable regardless.
pub const MAX_SESSION_AVAILABLE_COMMANDS: usize = 256;

/// Metadata key holding the latest advertised session config-option list.
pub const SESSION_METADATA_CONFIG_OPTIONS: &str = "config_options";
/// Companion timestamp key so consumers can reason about staleness.
pub const SESSION_METADATA_CONFIG_OPTIONS_UPDATED_AT: &str = "config_options_updated_at";
/// Bound on the stored option list, mirroring the available-commands cap.
pub const MAX_SESSION_CONFIG_OPTIONS: usize = 64;

/// Compact projection of an ACP `AvailableCommand`; `_meta` is deliberately
/// dropped, leaving the verbatim `session.update` event as the full record.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionAvailableCommand {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionActivityRecord {
    pub id: String,
    pub target_id: String,
    pub agent_session_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: String,
    pub agent_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub last_activity_at: String,
    pub last_activity_from: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatusRecord {
    pub id: String,
    pub target_id: String,
    pub agent_session_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: String,
    pub agent_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub last_activity_at: String,
    pub last_activity_from: String,
    pub latest_prompt: Option<SessionStatusPromptRecord>,
    /// The session's oldest pending ACP permission request; for a root, its
    /// subagents' requests count too.
    pub pending_permission: Option<SessionStatusPermissionRecord>,
    pub prompt_stream_started_at: Option<String>,
    pub change_seq: u64,
    pub event_seq: u64,
    /// The agent's work state for a subagent session; `None` for any other session.
    pub subagent: Option<SubagentStatusRecord>,
    /// The agent runs a turn it started itself on this session.
    pub agent_turn: bool,
    pub plan_progress: Option<PlanProgress>,
}

/// Work running now: subagents reported `running` or `requires_action`, background tasks of
/// root sessions and of subagents, and agent-started turns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunningWorkRecord {
    pub subagents: u64,
    pub background_tasks: u64,
    pub subagent_background_tasks: u64,
    pub agent_turns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentStatusRecord {
    pub state_json: Option<String>,
    pub state_current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatusPromptRecord {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: String,
    pub stop_reason: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub message_id: Option<String>,
    pub message_id_acknowledged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatusPermissionRecord {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    /// The session that raised the request: a root's own, or one of its subagents.
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartBlockerRecord {
    pub session_id: String,
    pub target_id: String,
    pub state: String,
    pub prompt_id: Option<String>,
    pub prompt_status: Option<String>,
    pub prompt_stop_reason: Option<String>,
    pub permission_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionUpdateBounds {
    pub first_updated_at: String,
    pub latest_updated_at: String,
    pub latest_status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSessionRecord {
    pub id: String,
    pub agent_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub metadata_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSessionRecord {
    pub id: String,
    pub agent_session_id: String,
    pub agent_id: String,
    pub cwd: String,
    pub title: Option<String>,
    pub updated_at: Option<String>,
    pub metadata_json: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListedSessionUpsertCounts {
    pub upserted: u32,
    pub updated: u32,
}

/// The prompt before a breakpoint, with the adapter-emitted message id that
/// anchors an AIR fork point at the end of its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecedingPromptRecord {
    pub id: String,
    pub agent_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRecord {
    pub id: String,
    pub session_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: String,
    pub stop_reason: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub prompt_json: String,
    pub message_id: Option<String>,
    pub message_id_acknowledged: bool,
    /// Internal failure taxonomy (see `FailureClass`), set only on terminal
    /// `errored`/`stalled` rows.
    pub failure_class: Option<String>,
    /// Free-form JSON envelope with class-specific failure details.
    pub failure_detail_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPromptRecord {
    pub id: String,
    pub session_id: String,
    pub prompt_json: String,
}

/// The terminal row a prompt task writes once its turn is over. `None`
/// writes SQL NULL, so a settle never inherits columns from an earlier status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSettlement<'a> {
    pub status: PromptStatus,
    pub stop_reason: Option<&'a str>,
    pub error_code: Option<&'a str>,
    pub error_message: Option<&'a str>,
    pub failure_class: Option<&'a str>,
    pub failure_detail_json: Option<&'a str>,
}

/// Payload naming how a prompt ended, shared by `prompt.settled` and `prompt.stall_resolved`.
pub fn prompt_outcome_payload(
    prompt_id: &str,
    status: PromptStatus,
    stop_reason: Option<&str>,
    error_code: Option<&str>,
) -> String {
    serde_json::json!({
        "prompt_id": prompt_id,
        "status": status.as_str(),
        "stop_reason": stop_reason,
        "error_code": error_code,
    })
    .to_string()
}

/// What `settle_prompt` did with the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptSettle {
    /// An in-flight row took the settlement.
    Applied,
    /// A `stalled` row took the settlement in place of the sweeper's verdict.
    ReplacedStall,
    /// The row was already terminal and was left as it was.
    AlreadyTerminal,
}

/// How long an in-flight prompt may go without a `session/update` before the
/// sweeper gives up on it: `quiet` normally, `open_tool_call` while the turn
/// has a tool call that has not completed or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptStaleThresholds {
    pub quiet: std::time::Duration,
    pub open_tool_call: std::time::Duration,
}

/// A prompt the sweeper flipped to `stalled`, with the threshold it exceeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StalledPrompt {
    pub prompt_id: String,
    pub session_id: String,
    pub threshold: std::time::Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptStatus {
    Pending,
    Running,
    Completed,
    Errored,
    Cancelled,
    /// Terminal status for prompts the runtime gave up on, kept distinct from
    /// `Errored` so clients can surface them separately.
    Stalled,
}

impl PromptStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptStatus::Pending => "pending",
            PromptStatus::Running => "running",
            PromptStatus::Completed => "completed",
            PromptStatus::Errored => "errored",
            PromptStatus::Cancelled => "cancelled",
            PromptStatus::Stalled => "stalled",
        }
    }

    /// True for statuses that will not transition further.
    pub fn terminal(self) -> bool {
        matches!(
            self,
            PromptStatus::Completed
                | PromptStatus::Errored
                | PromptStatus::Cancelled
                | PromptStatus::Stalled
        )
    }
}

impl std::str::FromStr for PromptStatus {
    type Err = StackError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "pending" => Ok(PromptStatus::Pending),
            "running" => Ok(PromptStatus::Running),
            "completed" => Ok(PromptStatus::Completed),
            "errored" => Ok(PromptStatus::Errored),
            "cancelled" => Ok(PromptStatus::Cancelled),
            "stalled" => Ok(PromptStatus::Stalled),
            other => Err(StackError::InvalidParam {
                field: "prompt_status",
                reason: format!("unknown prompt status `{other}`"),
            }),
        }
    }
}

/// Root-cause taxonomy for terminal prompt rows, persisted as snake_case
/// strings in `prompts.failure_class`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// Agent-side request failure (ACP protocol error, bad request shape).
    AgentRequest,
    /// Upstream inference service returned a 5xx-style failure.
    Inference5xx,
    /// Upstream inference service returned a 4xx-style failure.
    Inference4xx,
    /// VM / sandbox layer failure (workspace mount, syscall guard, etc.).
    Vm,
    /// SQLite-level failure (constraint violation, IO error).
    Sqlite,
    /// Daemon-level failure (supervisor crash, runtime panic).
    Daemon,
    /// Agent subprocess failure (binary crash, missing stream).
    AgentProcess,
    /// Inactivity threshold exceeded; paired with `PromptStatus::Stalled`.
    Stalled,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureClass::AgentRequest => "agent_request",
            FailureClass::Inference5xx => "inference_5xx",
            FailureClass::Inference4xx => "inference_4xx",
            FailureClass::Vm => "vm",
            FailureClass::Sqlite => "sqlite",
            FailureClass::Daemon => "daemon",
            FailureClass::AgentProcess => "agent_process",
            FailureClass::Stalled => "stalled",
        }
    }
}

impl std::str::FromStr for FailureClass {
    type Err = StackError;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "agent_request" => Ok(FailureClass::AgentRequest),
            "inference_5xx" => Ok(FailureClass::Inference5xx),
            "inference_4xx" => Ok(FailureClass::Inference4xx),
            "vm" => Ok(FailureClass::Vm),
            "sqlite" => Ok(FailureClass::Sqlite),
            "daemon" => Ok(FailureClass::Daemon),
            "agent_process" => Ok(FailureClass::AgentProcess),
            "stalled" => Ok(FailureClass::Stalled),
            other => Err(StackError::InvalidParam {
                field: "failure_class",
                reason: format!("unknown failure class `{other}`"),
            }),
        }
    }
}

pub(super) fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        id: row.get(0)?,
        target_id: row.get(1)?,
        agent_session_id: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        status: row.get(5)?,
        agent_id: row.get(6)?,
        cwd: row.get(7)?,
        title: row.get(8)?,
        metadata_json: row.get(9)?,
        change_seq: sequence_column(row, 10)?,
        event_seq: sequence_column(row, 11)?,
        plan_progress: plan_progress_columns(row, 12)?,
    })
}

/// The plan progress in the three columns from `first` on: total, completed, in progress.
pub(super) fn plan_progress_columns(
    row: &rusqlite::Row<'_>,
    first: usize,
) -> rusqlite::Result<Option<PlanProgress>> {
    let Some(total) = row.get(first)? else {
        return Ok(None);
    };
    Ok(Some(PlanProgress {
        total,
        completed: row.get(first + 1)?,
        in_progress: row.get(first + 2)?,
    }))
}

pub(super) fn row_to_prompt(row: &rusqlite::Row<'_>) -> rusqlite::Result<PromptRecord> {
    Ok(PromptRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        created_at: row.get(2)?,
        updated_at: row.get(3)?,
        status: row.get(4)?,
        stop_reason: row.get(5)?,
        error_code: row.get(6)?,
        error_message: row.get(7)?,
        prompt_json: row.get(8)?,
        message_id: row.get(9)?,
        message_id_acknowledged: row.get::<_, i64>(10)? != 0,
        failure_class: row.get(11)?,
        failure_detail_json: row.get(12)?,
    })
}
