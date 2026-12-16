//! Live ACP bridge: spawns an ACP agent subprocess, drives the `initialize`
//! handshake, and owns the newline-delimited JSON-RPC connection to it until
//! shutdown.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentNotification, BooleanConfigOptionCapabilities, CancelNotification, ClientCapabilities,
    ClientSessionCapabilities, CloseSessionRequest, CreateTerminalRequest, CursorId,
    DeleteSessionRequest, FileSystemCapabilities, ForkSessionRequest, ForkSessionResponse,
    Implementation, InitializeRequest, InitializeResponse, KillTerminalRequest,
    ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, McpServer, NewSessionRequest,
    NewSessionResponse, PromptRequest, PromptResponse, ReadTextFileRequest, ReleaseTerminalRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    ResumeSessionRequest, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigOptionsCapabilities, SessionConfigValueId, SessionCursorsCapabilities, SessionId,
    SessionInfo, SessionModeId, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
    SetSessionModeRequest, SetSessionModeResponse, TerminalOutputRequest,
    WaitForTerminalExitRequest, WriteTextFileRequest,
};
use agent_client_protocol::{Agent, Client};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as TokioMutex, Notify, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::config::AgentConfig;
use crate::error::{Result, StackError};
use crate::runtime::agent::acp_codec::{
    AcpFsContext, AttachWindow, SessionCounts, SessionNotificationSender, SessionQueueItem,
    auto_approve_acp_permission, enqueue_session_notification, handle_read_text_file,
    handle_write_text_file, resolve_acp_permission, spawn_session_notification_queue,
};
use crate::runtime::agent::acp_terminal::{
    TerminalHandlerContext, TerminalRegistry, handle_create_terminal, handle_kill_terminal,
    handle_release_terminal, handle_terminal_output, handle_wait_for_terminal_exit,
};
use crate::runtime::agent::inference_failure::{self, Classified};
use crate::runtime::mediation::permissions::PermissionService;
use crate::runtime::process_runner::kill_tokio_process_group;
use crate::state::FailureClass;

mod agent_stderr;
mod capabilities;
mod process_env;
mod sessions;
mod spawn;

use self::process_env::build_agent_process_env;

pub use self::capabilities::{
    AgentCapabilitiesDto, IGNORED_FEATURE_AGENT_CONFIG_OPTION, IGNORED_FEATURE_AGENT_EFFORT,
    IGNORED_FEATURE_AGENT_MODE, IGNORED_FEATURE_AGENT_MODEL, IGNORED_FEATURE_MCP_SERVER,
    IgnoredFeature, McpSkipReason, PartitionedMcpServers, SkippedMcpServer,
};
pub(crate) use self::process_env::{
    ENDPOINT_VERDICT_AGENT_IDS, KIMI_CODE_AGENT_ID, KIMI_MANAGED_ENV_PREFIX,
    PI_ACP_PROVIDER_MODELS_ENV, RUNTIME_MANAGED_LAUNCH_ENV, hidden_native_providers,
    kimi_lane_for_provider_id, probed_native_models,
};
pub use self::sessions::ForkPoint;
pub(crate) use self::spawn::resolve_command_path;
pub(crate) use self::spawn::workload_process_path;

pub use crate::runtime::agent::acp_codec::{
    ForkExtensions, PendingSessionUpdates, air_fork_point_message_id, air_fork_point_meta,
    fork_request_meta, prompt_response_cursor_id, session_config_id_for_value,
    session_config_values, session_mode_selection_for_value, session_mode_values,
    session_model_selection_for_value, session_model_values, user_prompt_chunk_payload,
};
pub use crate::runtime::agent::acp_terminal::TerminalCommandLog;
pub use crate::runtime::agent::session_changes::SessionChangesHandle;
pub use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

/// How the bridge answers agent-initiated `session/request_permission` calls.
#[derive(Clone)]
pub enum AcpPermissionPolicy {
    /// No operator channel (model-discovery probes): answer `cancelled`.
    Cancel,
    /// Daemon path: durable, operator-decided permissions.
    Service(PermissionService),
    /// `acps agent test`: no operator to ask, so allow-kind options are
    /// approved on the spot.
    AutoApprove,
}

impl From<Option<PermissionService>> for AcpPermissionPolicy {
    fn from(service: Option<PermissionService>) -> Self {
        match service {
            Some(service) => Self::Service(service),
            None => Self::Cancel,
        }
    }
}

/// Deadline for `initialize`. Deliberately generous: a cold first launch on a
/// freshly provisioned host failed hosted init's `provider_configure` at 15s.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);

/// Window between the shutdown signal and SIGKILLing the agent child.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Poll cadence for the child exit watcher. ACP transports can remain parked
/// until orderly shutdown, so process death is observed directly.
const CHILD_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The acp-stack extension request that hands an adapter the env its later agent launches take.
pub const LAUNCH_ENV_METHOD: &str = "_acpStack/launch_env";

/// `_acpStack/launch_env` params, each request the whole state: `env` to set, `unset` to remove
/// from the adapter's inherited env, `hide_providers` the full hide list.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchEnvRequest {
    pub env: std::collections::BTreeMap<String, String>,
    pub unset: Vec<String>,
    pub hide_providers: Vec<String>,
}

impl std::fmt::Debug for LaunchEnvRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Values are key material; names are not secret.
        f.debug_struct("LaunchEnvRequest")
            .field("env_names", &self.env.keys().collect::<Vec<_>>())
            .field("unset", &self.unset)
            .field("hide_providers", &self.hide_providers)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentSessionConfigCategory {
    Mode,
    Model,
    Effort,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSessionModelSelection {
    ConfigOption { config_id: String },
}

/// How a resolved mode value must be applied. `config_options` is authoritative;
/// the native `modes` lane is used only when no mode config option is advertised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSessionModeSelection {
    /// Advertised as a `config_options` select; applied via `session/set_config_option`.
    ConfigOption { config_id: String },
    /// Advertised in `NewSessionResponse.modes`; applied via `session/set_mode`.
    NativeMode { mode_id: String },
}

impl AgentSessionConfigCategory {
    pub fn id(self) -> &'static str {
        match self {
            Self::Mode => "mode",
            Self::Model => "model",
            Self::Effort => "effort",
        }
    }

    pub(super) fn matches(self, category: &SessionConfigOptionCategory) -> bool {
        matches!(
            (self, category),
            (Self::Mode, SessionConfigOptionCategory::Mode)
                | (Self::Model, SessionConfigOptionCategory::Model)
                | (Self::Effort, SessionConfigOptionCategory::ThoughtLevel)
        )
    }

    // ACP reserves the `thought_level` category but not the option id, and
    // shipping adapters disagree on it (claude-agent-acp uses `effort`,
    // codex-acp uses `reasoning_effort`), so the fallback accepts both.
    pub(crate) fn matches_id(self, id: &str) -> bool {
        match self {
            Self::Effort => id == "effort" || id == "reasoning_effort",
            Self::Mode | Self::Model => id == self.id(),
        }
    }
}

/// One spawned agent + its live ACP connection. Single-use lifecycle: `spawn`
/// once, hold while the agent should run, then `shutdown()` exactly once.
pub struct AcpBridge {
    /// Named in every failed-request error, so a 502 identifies the adapter that refused.
    agent_id: String,
    /// The supervisor target this bridge serves; `None` for bridges spawned outside one.
    target_id: Option<String>,
    stderr: agent_stderr::StderrCapture,
    child: Arc<TokioMutex<Option<Child>>>,
    /// Present under `off` with a workload identity: the only way to stop a different-uid
    /// agent tree there. Dropping the bridge kills and removes it.
    cgroup: Option<crate::runtime::sandbox::WorkloadCgroup>,
    capabilities: AgentCapabilitiesDto,
    /// Cloneable handle for dispatching to the agent; `None` once `shutdown()`
    /// has cleared it.
    connection: TokioMutex<Option<ConnectionTo<Agent>>>,
    shutdown_tx: TokioMutex<Option<oneshot::Sender<()>>>,
    connection_task: TokioMutex<Option<JoinHandle<()>>>,
    planned_shutdown: Arc<AtomicBool>,
    exit_rx: watch::Receiver<Option<AcpBridgeExit>>,
    spawn_pid: Option<u32>,
    /// Held so `shutdown()` can flush pending `session/update` writes.
    sink: Arc<dyn SessionEventSink>,
    notification_drain: Arc<NotificationDrain>,
    /// The session-notification worker's queue, for holding and releasing the
    /// updates of sessions whose local row is not written yet.
    notification_queue: SessionNotificationSender,
    /// Live client terminals. Their children run in their own process groups,
    /// so shutdown MUST drain this registry explicitly; the agent-pgroup kill
    /// never reaches them.
    terminals: Arc<TerminalRegistry>,
    /// Agent session ids this bridge instance has opened, through `session/new`,
    /// `session/load`, `session/resume`, or `session/fork`. An adapter only
    /// knows the sessions its own process opened, so a durable `sessions` row
    /// says nothing about whether the currently running adapter can be prompted
    /// for it; this set does.
    attached_sessions: TokioMutex<HashSet<String>>,
    /// Agent session ids with a `session/load` or `session/resume` in flight.
    attaching_sessions: Mutex<SessionCounts>,
    /// The launch-env overlay names this process was spawned with, which a later push must
    /// unset once the overlay drops them.
    launch_env_overlay_names: std::collections::BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpBridgeExitReason {
    Shutdown,
    ProcessExited,
    ConnectionEnded,
    ConnectionError,
}

impl AcpBridgeExitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::ProcessExited => "process_exited",
            Self::ConnectionEnded => "connection_ended",
            Self::ConnectionError => "connection_error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpBridgeExit {
    pub pid: Option<u32>,
    pub planned: bool,
    pub reason: AcpBridgeExitReason,
    pub message: Option<String>,
    pub exit_status: Option<i32>,
    /// Signal that killed the agent process, when it died on one.
    pub signal: Option<String>,
}

#[derive(Default)]
pub(super) struct NotificationDrain {
    positions: Mutex<NotificationPositions>,
    changed: Notify,
}

#[derive(Default)]
struct NotificationPositions {
    next: u64,
    /// A set rather than a completed count: a guard dropped on a failed send
    /// leaves out of order.
    in_flight: BTreeSet<u64>,
}

pub(super) struct NotificationGuard {
    drain: Arc<NotificationDrain>,
    position: u64,
}

impl NotificationDrain {
    pub(super) fn enter(self: &Arc<Self>) -> NotificationGuard {
        let mut positions = self.positions();
        let position = positions.next;
        positions.next += 1;
        positions.in_flight.insert(position);
        NotificationGuard {
            drain: Arc::clone(self),
            position,
        }
    }

    fn positions(&self) -> MutexGuard<'_, NotificationPositions> {
        self.positions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn wait_idle(&self) {
        self.wait_at_most(0).await;
    }

    pub(super) async fn wait_at_most(&self, maximum: usize) {
        self.wait_until(|positions| positions.in_flight.len() <= maximum)
            .await;
    }

    /// Wait for every notification that entered before this call, ignoring any
    /// that enter while it waits.
    pub(super) async fn wait_received_before_now(&self) {
        let before = self.positions().next;
        self.wait_until(|positions| {
            positions
                .in_flight
                .first()
                .is_none_or(|oldest| *oldest >= before)
        })
        .await;
    }

    async fn wait_until(&self, done: impl Fn(&NotificationPositions) -> bool) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            // Register the waiter before re-checking: notify_waiters() stores
            // no permit, so a wakeup fired between an unregistered check and
            // the await would be lost and the last guard drop never notifies
            // again.
            notified.as_mut().enable();
            if done(&self.positions()) {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for NotificationGuard {
    fn drop(&mut self) {
        self.drain.positions().in_flight.remove(&self.position);
        self.drain.changed.notify_waiters();
    }
}

impl AcpBridge {
    /// The adapter's newest stderr lines, redacted; empty when it wrote nothing.
    pub fn stderr_tail(&self) -> String {
        self.stderr.tail.snapshot()
    }

    pub fn capabilities(&self) -> &AgentCapabilitiesDto {
        &self.capabilities
    }

    /// Best-effort pid of the spawned child, captured at spawn time.
    pub fn pid(&self) -> Option<u32> {
        self.spawn_pid
    }

    /// Whether this bridge instance has opened `agent_session_id` since it
    /// started. Callers that dispatch a session-scoped request use it to decide
    /// whether the session must be re-attached first.
    pub async fn has_attached_session(&self, agent_session_id: &str) -> bool {
        self.attached_sessions
            .lock()
            .await
            .contains(agent_session_id)
    }

    /// Whether `agent_session_id` is attached with no load or resume of it in flight. ACP
    /// keeps the subagent controls an agent grants on a root unusable until its attach
    /// succeeds.
    pub async fn has_settled_attach(&self, agent_session_id: &str) -> bool {
        let attaching = self.attaching_sessions().contains(agent_session_id);
        !attaching && self.has_attached_session(agent_session_id).await
    }

    fn attaching_sessions(&self) -> MutexGuard<'_, SessionCounts> {
        self.attaching_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a session the agent has just confirmed it holds open.
    async fn mark_session_attached(&self, agent_session_id: &str) {
        self.attached_sessions
            .lock()
            .await
            .insert(agent_session_id.to_owned());
    }

    /// Forget a session the agent no longer holds open, so a later prompt for
    /// it re-attaches rather than dispatching into a session the adapter closed.
    async fn forget_attached_session(&self, agent_session_id: &str) {
        self.attached_sessions.lock().await.remove(agent_session_id);
    }

    pub fn subscribe_exit(&self) -> watch::Receiver<Option<AcpBridgeExit>> {
        self.exit_rx.clone()
    }

    pub fn planned_shutdown(&self) -> bool {
        self.planned_shutdown.load(Ordering::SeqCst)
    }

    pub async fn try_wait_child(&self) -> Result<Option<std::process::ExitStatus>> {
        let mut guard = self.child.lock().await;
        let Some(child) = guard.as_mut() else {
            return Ok(None);
        };
        let Some(status) = child
            .try_wait()
            .map_err(|source| StackError::AgentSpawnFailed { source })?
        else {
            return Ok(None);
        };
        *guard = None;
        Ok(Some(status))
    }

    /// Gracefully tear down the agent on a bounded timeline. Idempotent.
    pub async fn shutdown(&self) -> Result<Option<std::process::ExitStatus>> {
        self.teardown(false).await
    }

    /// Tear down a provisional probe by killing the process group before the
    /// client IO loop drops stdout, so one-shot discovery does not surface
    /// adapter-side broken-pipe stack traces after values were read.
    pub async fn terminate_probe(&self) -> Result<Option<std::process::ExitStatus>> {
        self.teardown(true).await
    }

    /// Shared teardown. `kill_first` SIGKILLs the process group before
    /// stopping the IO loop; the graceful path stops the loop first so the
    /// child can exit on stdin closure, escalating only if it does not.
    async fn teardown(&self, kill_first: bool) -> Result<Option<std::process::ExitStatus>> {
        self.planned_shutdown.store(true, Ordering::SeqCst);
        // Clear the cloneable handle so any in-flight session calls fail
        // fast with `AgentNotRunning` rather than hanging on a dead IO loop.
        self.clear_connection().await;
        // Terminals run in their own process groups, so the agent-pgroup
        // SIGKILL below would orphan them.
        self.terminals.drain_all().await;

        if !kill_first {
            self.stop_connection_task().await;
        }

        let status = match self.child.lock().await.take() {
            Some(mut child) => {
                // Process-group SIGKILL rather than a plain child kill, so
                // grandchildren the agent forked (MCP servers, tool
                // subprocesses) die with it.
                if kill_first {
                    self.kill_tree(&mut child);
                }
                match timeout(SHUTDOWN_GRACE, child.wait()).await {
                    Ok(Ok(status)) => Some(status),
                    Ok(Err(err)) => {
                        if kill_first {
                            tracing::warn!(error = %crate::error::report(&err), agent_id = %self.agent_id, "acp bridge: wait failed after probe kill");
                        } else {
                            tracing::warn!(error = %crate::error::report(&err), agent_id = %self.agent_id, "acp bridge: wait failed");
                            self.kill_tree(&mut child);
                        }
                        None
                    }
                    Err(_) => {
                        if !kill_first {
                            self.kill_tree(&mut child);
                            if let Err(error) = child.wait().await {
                                tracing::warn!(error = %crate::error::report(&error), agent_id = %self.agent_id, "acp bridge: wait after kill failed");
                            }
                        }
                        None
                    }
                }
            }
            None => None,
        };
        // The agent is gone; anything left in its cgroup is an orphaned descendant.
        if let Some(cgroup) = &self.cgroup {
            cgroup.kill();
        }
        self.stderr.finish().await;

        if kill_first {
            self.stop_connection_task().await;
        }

        Ok(status)
    }

    /// Process-group SIGKILL plus `cgroup.kill`, which reaches a different-uid agent the
    /// group signal cannot.
    fn kill_tree(&self, child: &mut Child) {
        kill_tokio_process_group(child);
        if let Some(cgroup) = &self.cgroup {
            cgroup.kill();
        }
    }

    async fn stop_connection_task(&self) {
        if let Some(tx) = self.shutdown_tx.lock().await.take()
            && tx.send(()).is_err()
        {
            tracing::debug!("acp bridge connection task already ended before the shutdown signal");
        }
        self.wait_connection_task().await;
        self.flush_notifications().await;
    }

    async fn clear_connection(&self) {
        let mut guard = self.connection.lock().await;
        *guard = None;
    }

    async fn wait_connection_task(&self) {
        let task = self.connection_task.lock().await.take();
        if let Some(mut task) = task {
            let sleep = tokio::time::sleep(SHUTDOWN_GRACE);
            tokio::pin!(sleep);
            tokio::select! {
                result = &mut task => {
                    if let Err(err) = result {
                        tracing::warn!(error = %crate::error::report(&err), agent_id = %self.agent_id, "acp bridge task panicked on shutdown");
                    }
                }
                _ = &mut sleep => {
                    task.abort();
                    if let Err(error) = task.await
                        && !error.is_cancelled()
                    {
                        tracing::warn!(error = %crate::error::report(&error), agent_id = %self.agent_id, "acp bridge task panicked while being aborted on shutdown");
                    }
                }
            }
        }
    }

    async fn flush_notifications(&self) {
        self.notification_drain.wait_idle().await;
        // Only safe to close the sink once every accepted notification append
        // task has finished enqueueing its row.
        self.sink.flush().await;
    }

    /// Wait until every `session/update` the agent has sent so far is durable.
    /// The sink stays open; this is the ordering barrier a new prompt takes
    /// before writing its own row. Updates arriving meanwhile, from any session,
    /// are not waited for. The SDK runs each notification callback to
    /// completion before dispatching the next message, so every update sent
    /// ahead of a response has entered by the time that response resolves.
    pub async fn drain_session_events(&self) {
        self.notification_drain.wait_received_before_now().await;
        self.sink.drain().await;
    }

    /// The fork anchors the turn that just ended on this session left. Taking them clears
    /// the slot, so the next turn cannot inherit this turn's anchors.
    pub async fn take_turn_anchors(
        &self,
        agent_session_id: &str,
    ) -> crate::runtime::agent::session_sink::TurnAnchors {
        self.sink.take_turn_anchors(agent_session_id).await
    }

    /// The configured id of the agent this bridge runs.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Forget the sink's local session id for a session whose local row was deleted.
    pub async fn forget_session(&self, agent_session_id: &str) {
        let abandon = SessionQueueItem::Abandon {
            agent_session_id: agent_session_id.to_owned(),
        };
        if self.notification_queue.send(abandon).is_err() {
            tracing::debug!(
                agent_session_id,
                "session/update worker already stopped; nothing held to abandon"
            );
        }
        self.sink.forget_session(agent_session_id).await;
    }
}

#[cfg(test)]
mod tests;
