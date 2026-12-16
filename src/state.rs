//! Durable runtime state backed by SQLite, with one leaf module per domain
//! table, the `StateStore` connection lifecycle in `core`, and the daemon's
//! shared writer-and-readers `StateHandle` in `handle`.

mod agent;
mod auth;
mod commands;
mod core;
mod deps_apply;
mod events;
mod handle;
mod ids;
mod init;
mod metrics;
mod permissions;
mod records;
mod rows;
mod schema;
mod security;
mod security_category;
mod sessions;
pub(crate) mod sink_outbox;
mod stack_update;

pub use agent::{
    AgentCapabilitiesRecord, AgentFailureRecord, AgentLifecycleEvent, AgentStartedProcess,
    INSTALLER_METHOD_APT, INSTALLER_METHOD_GITHUB, INSTALLER_METHOD_NATIVE, INSTALLER_METHOD_NPM,
    INSTALLER_METHOD_SHELL, INSTALLER_OPERATION_INSTALL, INSTALLER_OPERATION_UPDATE,
    INSTALLER_OUTPUT_CAP_BYTES, INSTALLER_STATUS_KEPT, INSTALLER_STATUS_RAN,
    INSTALLER_STATUS_RUNNING, InstallerRun, InstallerRunFinish, InstallerRunInput,
    default_installer_log_base,
};
pub use auth::{AuthFailure, AuthFailureFilter, AuthKeyRecord};
pub use commands::{CommandOrigin, CommandRecord, CommandStatus, NewCommandRecord};
pub use core::{StateStore, default_state_path};
pub use deps_apply::{
    DEPS_APPLY_ABANDONED_ERROR_CODE, DEPS_APPLY_NULL_PID_GRACE, DEPS_APPLY_ORIGIN_API,
    DEPS_APPLY_ORIGIN_CLI, DEPS_APPLY_ORIGIN_INIT, DEPS_APPLY_ORIGIN_INIT_BACKGROUND,
    DEPS_APPLY_RUN_FAILED, DEPS_APPLY_RUN_PRIVILEGE_BLOCKED, DEPS_APPLY_RUN_RUNNING,
    DEPS_APPLY_RUN_SUCCEEDED, DepsApplyRunFinish, DepsApplyRunRecord, NewDepsApplyRun,
};
pub use events::{
    EVENT_SOURCE_ACP, EVENT_SOURCE_API, EVENT_SOURCE_CLI, EVENT_SOURCE_COMMAND, EVENT_SOURCE_LOCAL,
    EVENT_SOURCE_PERMISSION, EVENT_SOURCE_SYSTEM, Event,
};
pub use handle::StateHandle;
pub use ids::{
    next_command_id, next_deps_apply_run_id, next_permission_decision_id,
    next_permission_request_id, next_prompt_id, next_prompt_message_id, next_session_id,
};
pub use init::{
    INIT_RUN_FAILED, INIT_RUN_PENDING, INIT_RUN_RUNNING, INIT_RUN_SUCCEEDED, INIT_STEP_FAILED,
    INIT_STEP_PENDING, INIT_STEP_RUNNING, INIT_STEP_SKIPPED, INIT_STEP_SUCCEEDED, InitRunRecord,
    InitStepRecord, NewInitRun, NewInitStep,
};
pub use metrics::{
    ApiConnectionMetrics, CommandMetrics, MetricsSummary, MetricsWindow, PermissionMetrics,
    PromptFailureMetrics, SecurityMetrics, SessionMetrics, StateCounts, TurnMetrics, UsageMetrics,
    WsConnectionMetrics,
};
pub use permissions::{
    NewPermissionRequest, PermissionDecisionRecord, PermissionRequestRecord, PermissionStatus,
};
pub use records::{CommandFilter, EventFilter, LogFilter, LogOrder, SessionFilter, SessionTree};
pub use security::{
    NewSecurityFinding, NewSecurityRun, SECURITY_FINDING_SEVERITY_CRITICAL,
    SECURITY_FINDING_SEVERITY_WARNING, SECURITY_RUN_FAILED, SECURITY_RUN_SUCCEEDED,
    SecurityFindingRow, SecurityRunFilter, SecurityRunRecord,
};
pub use security_category::SecurityCategory;
pub use sessions::{
    AgentTurnChange, BackgroundTaskChange, BackgroundTaskRecord, PlanProgress, RunningWorkRecord,
};
pub use sessions::{
    DEFAULT_SESSION_ACTIVITY_THRESHOLD, DEFAULT_SESSION_STATUS_WINDOW,
    EVENT_KIND_MCP_SESSION_SKIPPED, EVENT_KIND_PERMISSION_APPROVED,
    EVENT_KIND_PERMISSION_CANCELLED, EVENT_KIND_PERMISSION_DENIED, EVENT_KIND_PERMISSION_EXPIRED,
    EVENT_KIND_PROMPT_ERRORED, EVENT_KIND_PROMPT_INFERENCE_FAILED, EVENT_KIND_PROMPT_SETTLED,
    EVENT_KIND_PROMPT_STALL_RESOLVED, EVENT_KIND_PROMPT_STALLED, EVENT_KIND_PROMPT_USAGE_REPORTED,
    EVENT_KIND_SESSION_ANNOTATION, EVENT_KIND_SESSION_AVAILABLE,
    EVENT_KIND_SESSION_CANCEL_REQUESTED, EVENT_KIND_SESSION_CAPABILITY_IGNORED,
    EVENT_KIND_SESSION_CREATED, EVENT_KIND_SESSION_FORK_INSTRUCTIONS_SKIPPED,
    EVENT_KIND_SESSION_FORK_TRIM_SKIPPED, EVENT_KIND_SESSION_LIST_SYNCED,
    EVENT_KIND_SESSION_SUBAGENT_ANNOUNCED, EVENT_KIND_SESSION_UPDATE, EVENT_KIND_TERMINAL_FINISHED,
    FailureClass, FieldPatch, ListedSessionRecord, ListedSessionUpsertCounts,
    MAX_SESSION_ANNOTATION_DATA_BYTES, MAX_SESSION_ANNOTATION_KIND_BYTES,
    MAX_SESSION_AVAILABLE_COMMANDS, MAX_SESSION_CONFIG_OPTIONS, MAX_SESSION_STATUS_WINDOW_SECS,
    MIN_SESSION_STATUS_WINDOW_SECS, NewPromptRecord, NewSessionRecord,
    PROMPT_SETTLED_EVENT_MESSAGE, PrecedingPromptRecord, PromptRecord, PromptSettle,
    PromptSettlement, PromptStaleThresholds, PromptStatus, RestartBlockerRecord,
    SESSION_ACTIVITY_ACTOR_AGENT, SESSION_ACTIVITY_ACTOR_USER, SESSION_METADATA_AVAILABLE_COMMANDS,
    SESSION_METADATA_AVAILABLE_COMMANDS_UPDATED_AT, SESSION_METADATA_CONFIG_OPTIONS,
    SESSION_METADATA_CONFIG_OPTIONS_UPDATED_AT, SESSION_STATUS_ACTIVE, SESSION_STATUS_AVAILABLE,
    SESSION_STATUS_CLOSED, SESSION_TOMBSTONE_RETENTION, SessionActivityRecord,
    SessionAvailableCommand, SessionChangeRecord, SessionChangesPage, SessionEventCursor,
    SessionRecord, SessionStatusPermissionRecord, SessionStatusPromptRecord, SessionStatusRecord,
    SessionUpdateBounds, StalledPrompt, SubagentApplied, SubagentPatch, SubagentRecord,
    SubagentRejection, SubagentStatusRecord, prompt_outcome_payload,
};
pub use stack_update::{
    NewStackUpdateRun, STACK_UPDATE_OPERATION_CHECK, STACK_UPDATE_OPERATION_INSTALL,
    STACK_UPDATE_STATUS_FAILED, STACK_UPDATE_STATUS_SKIPPED, STACK_UPDATE_STATUS_SUCCEEDED,
    StackUpdateRun,
};
