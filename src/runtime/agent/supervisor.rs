//! Runtime supervisor lifecycle hooks: [`ServerLifecycle`] for the daemon's own
//! start/stop rows, [`AgentSupervisor`] for the spawned ACP agent's state machine.

mod bridge;
mod list_sync;
mod parse;
mod prompts;
mod session_locks;
mod sessions;

use std::collections::HashMap;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum wall time `cancel_all_prompts` will spend awaiting in-flight prompt
/// tasks during agent shutdown. We cancel first, then drain; if a task ignores
/// cancellation for longer than this we detach and let the bridge teardown
/// finish closing the connection, which surfaces the error to the task on its
/// next attempted ACP send.
const PROMPT_DRAIN_BUDGET: Duration = Duration::from_secs(5);

/// Maximum wall time `cancel_session` waits for a live prompt to actually
/// settle after ACP `session/cancel` went out. An adapter that accepts the
/// notification without ending the turn must be reported as a failed cancel,
/// not a successful one, so the wait is bounded rather than optimistic. Kept
/// below the 30s per-request deadline a supervising client typically applies,
/// leaving margin for the response to travel back.
const PROMPT_CANCEL_SETTLE_BUDGET: Duration = Duration::from_secs(20);

/// Poll cadence for the durable prompt row while waiting out a cancel. The
/// prompt task writes the terminal status from its own task, so the row is the
/// only place the settle becomes observable.
const PROMPT_CANCEL_SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// List syncs that send one pending Agent-side delete before giving up on it; its
/// session still stays out of later listings.
const PENDING_SESSION_DELETE_MAX_ATTEMPTS: u32 = 3;

/// Fork `instructions` the agent does not advertise taking.
const FORK_INSTRUCTIONS_SKIP: ForkExtensionSkip = ForkExtensionSkip {
    kind: EVENT_KIND_SESSION_FORK_INSTRUCTIONS_SKIPPED,
    message: "fork instructions skipped for session",
    capability: "_meta.acpStack.forkInstructions",
};

/// A fork `trim` the agent does not advertise performing.
const FORK_TRIM_SKIP: ForkExtensionSkip = ForkExtensionSkip {
    kind: EVENT_KIND_SESSION_FORK_TRIM_SKIPPED,
    message: "fork trim skipped for session",
    capability: "_meta.acpStack.forkTrim",
};

/// Decision reason recorded on permission requests settled by a session cancel.
const CANCELLED_SESSION_PERMISSION_REASON: &str = "session-cancelled";

/// Small fixed delay before an `on-crash` restart. This keeps a fast-crashing
/// harness from tight-looping while preserving the current single-retry
/// restart-policy shape (`never` vs `on-crash`).
const AGENT_CRASH_RESTART_BACKOFF: Duration = Duration::from_millis(250);

/// Poll cadence for child-process exit detection. The ACP SDK task can remain
/// parked waiting for orderly shutdown after stdio EOF, so the supervisor also
/// observes the subprocess directly.
const AGENT_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a lazy start will ride out a spawn that is already in flight. The
/// initialize handshake takes seconds on a cold box (adapter spawn plus the
/// harness reading its own config), and a request that lands mid-spawn should
/// use that agent rather than fail on a transient state.
const AGENT_LAZY_START_WAIT: Duration = Duration::from_secs(30);

/// Poll cadence while waiting out an in-flight `Starting` transition.
const AGENT_LAZY_START_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// `[agent].restart` value that opts the target out of every runtime-initiated
/// spawn: no crash restart, and no lazy start on a request either.
pub const AGENT_RESTART_NEVER: &str = "never";

use agent_client_protocol::v1::schema::{
    ContentBlock, McpServer, PromptRequest, PromptResponse, SessionConfigOption,
    SessionConfigOptionValue, SessionConfigValueId, SessionId as AcpSessionId, StopReason,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as TokioMutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{AgentConfig, Config};
use crate::error::{Result, StackError};
use crate::events::EventHub;
use crate::runtime::agent::acp_bridge::{
    AcpBridge, AcpBridgeExit, AcpBridgeExitReason, AgentCapabilitiesDto,
    AgentSessionConfigCategory, AgentSessionModeSelection, ForkExtensions, ForkPoint,
    IGNORED_FEATURE_AGENT_CONFIG_OPTION, IGNORED_FEATURE_AGENT_EFFORT, IGNORED_FEATURE_AGENT_MODE,
    IGNORED_FEATURE_AGENT_MODEL, IgnoredFeature, LAUNCH_ENV_METHOD, LaunchEnvRequest,
    PartitionedMcpServers, SessionEventSink, SkippedMcpServer, StateStoreSessionSink,
    prompt_response_cursor_id, resolve_command_path, session_config_id_for_value,
    session_mode_selection_for_value, user_prompt_chunk_payload,
};
use crate::runtime::agent::agent_headless_config::provision_for_launch;
use crate::runtime::agent::model_discovery::{
    effort_value_is_explicit_without_discovery, model_applies_from_disk_only,
};
use crate::runtime::agent::provider_keys::{ResolvedAgentEnvironment, ResolvedProviderSnapshot};
use crate::runtime::agent::session_changes::SessionChangesHandle;
use crate::runtime::install::agent_registry::ForkPointDialect;
use crate::runtime::mediation::permissions::PermissionService;
use crate::secrets::SecretStore;
use crate::state::{
    EVENT_KIND_MCP_SESSION_SKIPPED, EVENT_KIND_PROMPT_ERRORED, EVENT_KIND_PROMPT_INFERENCE_FAILED,
    EVENT_KIND_PROMPT_SETTLED, EVENT_KIND_PROMPT_STALL_RESOLVED, EVENT_KIND_PROMPT_USAGE_REPORTED,
    EVENT_KIND_SESSION_AVAILABLE, EVENT_KIND_SESSION_CANCEL_REQUESTED,
    EVENT_KIND_SESSION_CAPABILITY_IGNORED, EVENT_KIND_SESSION_CREATED,
    EVENT_KIND_SESSION_FORK_INSTRUCTIONS_SKIPPED, EVENT_KIND_SESSION_FORK_TRIM_SKIPPED,
    EVENT_KIND_SESSION_UPDATE, EVENT_SOURCE_ACP, EVENT_SOURCE_SYSTEM, FailureClass,
    ListedSessionRecord, NewPromptRecord, NewSessionRecord, PROMPT_SETTLED_EVENT_MESSAGE,
    PromptRecord, PromptSettle, PromptSettlement, PromptStatus, SESSION_STATUS_ACTIVE,
    SESSION_STATUS_CLOSED, SessionRecord, StateHandle, StateStore, next_prompt_id,
    next_prompt_message_id, next_session_id, prompt_outcome_payload,
};

use self::bridge::*;
use self::list_sync::*;
use self::parse::*;
use self::session_locks::SessionLocks;

pub(crate) use self::parse::resolve_session_cwd;
pub use self::parse::{parse_mcp_servers, parse_prompt_blocks, resolve_agent_env};

pub struct ServerLifecycle {
    started_at: Instant,
}

impl ServerLifecycle {
    /// Record `server.starting` while the store is still a direct handle, then
    /// hand back a lifecycle handle that tracks elapsed wall time for the
    /// `server.stopped` payload. No `status` topic fan-out here because the
    /// event hub is constructed inside `AppState::with_effective_bind`, which
    /// has not run yet at this point, and a subscriber cannot exist before
    /// the listener accepts its first connection anyway.
    pub fn starting(state: &StateStore, bind: &str) -> Result<Self> {
        let payload = json!({ "bind": bind }).to_string();
        state.append_agent_lifecycle("server.starting", "acps serve starting", &payload)?;
        Ok(Self {
            started_at: Instant::now(),
        })
    }

    /// Record `server.started` after the listener is bound, through the same
    /// `StateHandle` the caller later hands to axum handlers. Publishes the row
    /// to the `status` topic.
    pub async fn started(
        &self,
        state: &StateHandle,
        event_hub: &EventHub,
        bind: &str,
    ) -> Result<()> {
        let data = json!({ "bind": bind });
        let payload = data.to_string();
        let row = state
            .write(move |store| {
                store.append_agent_lifecycle("server.started", "acps serve listening", &payload)
            })
            .await?;
        event_hub.publish_status_event(&row.id, &row.created_at, "server.started", data);
        Ok(())
    }

    /// Record `server.stopped` with elapsed wall time. Called from the shutdown
    /// arm after axum's graceful-shutdown future resolves.
    pub async fn stopped(
        &self,
        state: &StateHandle,
        event_hub: &EventHub,
        reason: &str,
    ) -> Result<()> {
        let elapsed_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        let data = json!({ "reason": reason, "elapsed_ms": elapsed_ms });
        let payload = data.to_string();
        let row = state
            .write(move |store| {
                store.append_agent_lifecycle("server.stopped", "acps serve stopped", &payload)
            })
            .await?;
        event_hub.publish_status_event(&row.id, &row.created_at, "server.stopped", data);
        Ok(())
    }
}

/// In-memory state machine for the active ACP agent. `Running` owns the live
/// `AcpBridge` behind an `Arc` so session dispatchers can clone the handle
/// out of the state mutex and call into the bridge without holding the lock
/// across `await` (which would block all other supervisor operations,
/// including status snapshots, for the duration of every prompt).
enum AgentState {
    Stopped,
    Starting,
    Running(Arc<AcpBridge>),
    Stopping,
    Updating,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentStateLabel {
    Stopped,
    Starting,
    Running,
    Stopping,
    Updating,
}

impl AgentStateLabel {
    fn from_state(state: &AgentState) -> Self {
        match state {
            AgentState::Stopped => Self::Stopped,
            AgentState::Starting => Self::Starting,
            AgentState::Running(_) => Self::Running,
            AgentState::Stopping => Self::Stopping,
            AgentState::Updating => Self::Updating,
        }
    }

    /// Canonical snake_case wire label. Matches the `#[serde(rename_all =
    /// "snake_case")]` annotation on this enum; carved out as a method so
    /// status/health handlers don't fall back to `format!("{:?}", ...)`,
    /// which would silently break for any multi-word variant added later.
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Updating => "updating",
        }
    }
}

/// Public snapshot of the supervisor: status handlers read this without
/// touching the bridge mutex.
#[derive(Debug, Clone)]
pub struct AgentSnapshot {
    pub state: AgentStateLabel,
    pub latest_capabilities: Option<AgentCapabilitiesDto>,
    pub pid: Option<u32>,
    pub loaded_providers: Option<Vec<ResolvedProviderSnapshot>>,
}

/// What a lazy-start caller should do next. Decided by
/// [`AgentSupervisor::await_start_readiness`] so the spawn decision stays
/// inside the supervisor's state machine instead of being re-derived from a
/// racy `snapshot()` by every request handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStartReadiness {
    /// A bridge is live; the request can proceed.
    Running,
    /// The supervisor is idle, so the caller may spawn the configured agent.
    NeedsStart,
    /// The supervisor is mid-stop or updating, or a concurrent spawn did not
    /// settle within `AGENT_LAZY_START_WAIT`. Callers keep surfacing
    /// `agent.not_running`.
    Unavailable,
}

/// Record the configured MCP servers left out of a session, each with its
/// reason. Silent when nothing was dropped so the common path adds no rows.
fn append_mcp_skipped_event(
    store: &StateStore,
    session_id: &str,
    skipped: &[SkippedMcpServer],
) -> Result<()> {
    if skipped.is_empty() {
        return Ok(());
    }
    tracing::warn!(
        session_id,
        skipped = skipped.len(),
        "MCP servers skipped for session"
    );
    let payload = json!({
        "session_id": session_id,
        "skipped": skipped,
    })
    .to_string();
    store.append_session_event(
        session_id,
        "warn",
        EVENT_KIND_MCP_SESSION_SKIPPED,
        "mcp servers skipped for session",
        &payload,
    )?;
    Ok(())
}

/// A fork extension a child was opened without: the `warn` row it records and the
/// advertisement it names as missing.
struct ForkExtensionSkip {
    kind: &'static str,
    message: &'static str,
    capability: &'static str,
}

/// Record that a fork child was opened without an extension its request carried, because
/// the agent does not advertise it. The payload names the capability, never the request's values.
fn append_fork_extension_skipped_event(
    store: &StateStore,
    session_id: &str,
    skip: &ForkExtensionSkip,
) -> Result<()> {
    tracing::warn!(
        session_id,
        capability = skip.capability,
        "{}: the agent does not advertise the capability",
        skip.message
    );
    let payload = json!({
        "session_id": session_id,
        "capability": skip.capability,
    })
    .to_string();
    store.append_session_event(session_id, "warn", skip.kind, skip.message, &payload)?;
    Ok(())
}

/// Record configured features (mode, model, effort) ignored for a session because the
/// agent does not advertise the backing capability. Silent when nothing was
/// ignored so the common path adds no rows.
fn append_capability_ignored_event(
    store: &StateStore,
    session_id: &str,
    ignored: &[IgnoredFeature],
) -> Result<()> {
    if ignored.is_empty() {
        return Ok(());
    }
    tracing::warn!(
        session_id,
        ignored = ignored.len(),
        "ignoring configured features the agent's capabilities cannot honor"
    );
    let payload = json!({
        "session_id": session_id,
        "ignored": ignored,
    })
    .to_string();
    store.append_session_event(
        session_id,
        "warn",
        EVENT_KIND_SESSION_CAPABILITY_IGNORED,
        "configured capabilities ignored for session",
        &payload,
    )?;
    Ok(())
}

/// Session attach result shared by create/load/resume/fork: the durable row,
/// the MCP server names actually sent to the agent, and the configured
/// features that were ignored for capability reasons.
#[derive(Debug)]
pub struct SessionAttachOutcome {
    pub record: SessionRecord,
    pub attached_mcp: Vec<String>,
    pub ignored: Vec<IgnoredFeature>,
}

/// `None` means "still transitioning, poll again". `Stopping` and `Updating`
/// are deliberate operator transitions, so they resolve immediately: spawning
/// under them would fight the operator that asked for the agent to go away.
fn readiness_for_state(state: &AgentState) -> Option<AgentStartReadiness> {
    match state {
        AgentState::Running(_) => Some(AgentStartReadiness::Running),
        AgentState::Stopped => Some(AgentStartReadiness::NeedsStart),
        AgentState::Stopping | AgentState::Updating => Some(AgentStartReadiness::Unavailable),
        AgentState::Starting => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionListSyncStatus {
    /// This request ran the sync.
    Synced,
    /// The counts and time of the running agent's last successful sync.
    Cached,
    /// The running agent lists sessions but no sync of it has succeeded yet.
    Pending,
    Unsupported,
    NotRunning,
}

impl SessionListSyncStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Cached => "cached",
            Self::Pending => "pending",
            Self::Unsupported => "unsupported",
            Self::NotRunning => "not_running",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListSyncResult {
    pub attempted: bool,
    pub status: SessionListSyncStatus,
    pub upserted: u32,
    pub updated: u32,
    pub synced_at: Option<String>,
}

impl SessionListSyncResult {
    fn without_sync(status: SessionListSyncStatus) -> Self {
        Self {
            attempted: false,
            status,
            upserted: 0,
            updated: 0,
            synced_at: None,
        }
    }
}

/// Per-prompt cancellation + join handle. We keep both so a `session/cancel`
/// can fire the token (asks the future to settle as cancelled) and so a slow
/// agent-shutdown path can also reap the background task.
struct PromptHandle {
    cancel: CancellationToken,
    join: JoinHandle<()>,
    session_id: String,
}

/// Owner of the single configured ACP agent's lifecycle.
///
/// Construction is cheap (no IO). The agent process is spawned on `start()`
/// and reaped on `stop()` (or `shutdown_on_serve_exit()` during daemon
/// shutdown). Methods are async because handlers may await across the
/// initialize handshake while holding state.
pub struct AgentSupervisor {
    state: Arc<TokioMutex<AgentState>>,
    capabilities: Arc<RwLock<Option<AgentCapabilitiesDto>>>,
    last_pid: Arc<RwLock<Option<u32>>>,
    loaded_providers: Arc<RwLock<Option<Vec<ResolvedProviderSnapshot>>>>,
    /// What a launch-env push handed the running adapter, or an apply recorded while the Agent was
    /// down, which an `on-crash` respawn takes in place of the start's.
    respawn_launch: Arc<RwLock<Option<RespawnLaunch>>>,
    /// In-flight prompt registry. Each entry is a fire-and-forget background
    /// task plus its cancellation token. We never block on these from
    /// session-tier handlers, because the durable `prompts` row is the source of
    /// truth for clients polling status.
    prompts: Arc<TokioMutex<HashMap<String, PromptHandle>>>,
    /// Submits and cancels hold the read side, stops hold the write side, so
    /// `restart auto` cannot pass an idle check while a new prompt has cloned the
    /// bridge but not yet inserted its durable prompt row.
    dispatch_gate: Arc<RwLock<()>>,
    /// Keeps a submit and a cancel on one session from interleaving between
    /// their in-flight check and their insert or send. Taken after the gate's
    /// read side; nothing holding one waits for the gate.
    session_locks: SessionLocks,
    list_sync: Arc<ListSyncShared>,
}

#[derive(Clone)]
struct SupervisorShared {
    state: Arc<TokioMutex<AgentState>>,
    capabilities: Arc<RwLock<Option<AgentCapabilitiesDto>>>,
    last_pid: Arc<RwLock<Option<u32>>>,
    loaded_providers: Arc<RwLock<Option<Vec<ResolvedProviderSnapshot>>>>,
    respawn_launch: Arc<RwLock<Option<RespawnLaunch>>>,
    list_sync: Arc<ListSyncShared>,
}

/// An env and the config it resolved from, so a respawn's native config and hide list cover that
/// provider set rather than the start's.
#[derive(Clone)]
struct RespawnLaunch {
    environment: ResolvedAgentEnvironment,
    config: Config,
}

#[derive(Clone)]
struct RestartContext {
    target_id: String,
    config: Config,
    agent: AgentConfig,
    workspace_root: String,
    home: PathBuf,
    env: HashMap<String, String>,
    providers: Vec<ResolvedProviderSnapshot>,
    state_store: StateHandle,
    session_changes: SessionChangesHandle,
    event_hub: EventHub,
    permissions: Option<crate::runtime::mediation::permissions::PermissionService>,
    sandbox: crate::config::SandboxConfig,
    shell: String,
    network_provider: Option<crate::extensions::NetworkProviderExtension>,
    list_sync_interval: Duration,
}

pub struct AgentStartRequest<'a> {
    pub target_id: &'a str,
    /// The config the launch resolves from, which also writes the agent's native config.
    pub config: &'a Config,
    pub agent: &'a AgentConfig,
    pub workspace_root: &'a str,
    /// Boot-time home of the daemon; the agent child and its terminals inherit
    /// this as HOME rather than re-reading the process env at spawn time.
    pub home: PathBuf,
    pub env: HashMap<String, String>,
    pub providers: Vec<ResolvedProviderSnapshot>,
    pub state: &'a StateHandle,
    pub session_changes: &'a SessionChangesHandle,
    pub event_hub: EventHub,
    pub permissions: Option<crate::runtime::mediation::permissions::PermissionService>,
    pub sandbox: crate::config::SandboxConfig,
    /// `[workspace].default_shell`: the interpreter client terminals run
    /// argv-less agent command lines under.
    pub shell: String,
    pub network_provider: Option<crate::extensions::NetworkProviderExtension>,
    /// `[prompts].sweep_interval`: how often the running agent's session list is
    /// synced into local state.
    pub list_sync_interval: Duration,
}

impl Default for AgentSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentSupervisor {
    pub fn new() -> Self {
        Self {
            state: Arc::new(TokioMutex::new(AgentState::Stopped)),
            capabilities: Arc::new(RwLock::new(None)),
            last_pid: Arc::new(RwLock::new(None)),
            loaded_providers: Arc::new(RwLock::new(None)),
            respawn_launch: Arc::new(RwLock::new(None)),
            prompts: Arc::new(TokioMutex::new(HashMap::new())),
            dispatch_gate: Arc::new(RwLock::new(())),
            session_locks: SessionLocks::default(),
            list_sync: Arc::new(ListSyncShared::default()),
        }
    }

    fn shared(&self) -> SupervisorShared {
        SupervisorShared {
            state: Arc::clone(&self.state),
            capabilities: Arc::clone(&self.capabilities),
            last_pid: Arc::clone(&self.last_pid),
            loaded_providers: Arc::clone(&self.loaded_providers),
            respawn_launch: Arc::clone(&self.respawn_launch),
            list_sync: Arc::clone(&self.list_sync),
        }
    }

    /// Snapshot of the running bridge for session dispatchers. Returns
    /// `AgentNotRunning` when stopped/starting/stopping, and handlers must
    /// surface that as the configured envelope error.
    async fn bridge(&self) -> Result<Arc<AcpBridge>> {
        let guard = self.state.lock().await;
        match &*guard {
            AgentState::Running(bridge) => Ok(Arc::clone(bridge)),
            _ => Err(StackError::AgentNotRunning),
        }
    }

    /// Spawn the configured agent and run the ACP `initialize` handshake.
    ///
    /// The caller is responsible for resolving `[agent].env` (via the secret
    /// store) and passing the resulting name->value map; that keeps the
    /// supervisor independent of secrets infrastructure and avoids opening
    /// the secret store in code paths whose `agent.env` is empty. `cwd`
    /// falls back to `workspace.root` per `docs/specs/acp/acp-bridge.md:60`.
    ///
    /// On success, records `agent.started` and an UPSERT into
    /// `agent_capabilities`. On failure, transitions back to `Stopped` so a
    /// retry can succeed without an intervening `stop`.
    pub async fn start(&self, request: AgentStartRequest<'_>) -> Result<AgentCapabilitiesDto> {
        // Atomically transition Stopped -> Starting under one lock so concurrent
        // starts cannot both spawn.
        {
            let mut guard = self.state.lock().await;
            match &*guard {
                AgentState::Stopped => {
                    *guard = AgentState::Starting;
                }
                AgentState::Starting
                | AgentState::Running(_)
                | AgentState::Stopping
                | AgentState::Updating => return Err(StackError::AgentAlreadyRunning),
            }
        }
        provision_for_launch(request.config, &request.home);

        let loaded_providers = request.providers.clone();
        let restart_context = RestartContext {
            target_id: request.target_id.to_owned(),
            config: request.config.clone(),
            agent: request.agent.clone(),
            workspace_root: request.workspace_root.to_owned(),
            home: request.home.clone(),
            env: request.env.clone(),
            providers: request.providers.clone(),
            state_store: request.state.clone(),
            session_changes: request.session_changes.clone(),
            event_hub: request.event_hub.clone(),
            permissions: request.permissions.clone(),
            sandbox: request.sandbox.clone(),
            shell: request.shell.clone(),
            network_provider: request.network_provider.clone(),
            list_sync_interval: request.list_sync_interval,
        };
        match self.do_start(request).await {
            Ok((capabilities, bridge)) => {
                let pid = bridge.pid();
                let bridge = Arc::new(bridge);
                {
                    let mut guard = self.state.lock().await;
                    *guard = AgentState::Running(Arc::clone(&bridge));
                }
                *self.capabilities.write().await = Some(capabilities.clone());
                *self.last_pid.write().await = pid;
                *self.loaded_providers.write().await = Some(loaded_providers);
                *self.respawn_launch.write().await = None;
                spawn_list_sync_loop(self.shared(), &bridge, &restart_context);
                spawn_bridge_exit_monitor(self.shared(), bridge, restart_context);
                Ok(capabilities)
            }
            Err(err) => {
                // Roll back to Stopped unconditionally so the next start can
                // proceed; `do_start` already tore down any partial bridge.
                {
                    let mut guard = self.state.lock().await;
                    *guard = AgentState::Stopped;
                }
                *self.last_pid.write().await = None;
                *self.loaded_providers.write().await = None;
                Err(err)
            }
        }
    }

    /// Inner half of `start`: between the `Starting` and `Running` state
    /// transitions. On any error, MUST shut down any bridge it spawned so
    /// the caller's rollback only needs to flip state.
    async fn do_start(
        &self,
        request: AgentStartRequest<'_>,
    ) -> Result<(AgentCapabilitiesDto, AcpBridge)> {
        spawn_agent_bridge(
            &request.home,
            request.target_id,
            request.agent,
            request.workspace_root,
            request.env,
            request.state,
            request.session_changes,
            request.event_hub,
            request.permissions,
            request.sandbox,
            request.shell,
            request.network_provider,
        )
        .await
    }

    /// Tear down the running agent. Returns the agent's exit status if
    /// available. Records `agent.stopped` regardless of clean exit.
    pub async fn stop(
        &self,
        target_id: &str,
        state: &StateHandle,
        event_hub: &EventHub,
    ) -> Result<Option<i32>> {
        let _dispatch_guard = self.dispatch_gate.write().await;
        self.stop_inner(target_id, state, event_hub).await
    }

    pub async fn stop_when_restart_safe(
        &self,
        target_id: &str,
        state: &StateHandle,
        event_hub: &EventHub,
    ) -> Result<std::result::Result<Option<i32>, Vec<crate::state::RestartBlockerRecord>>> {
        let _dispatch_guard = self.dispatch_gate.write().await;
        let blockers_target_id = target_id.to_owned();
        let blockers = state
            .read(move |store| store.query_restart_blockers(Some(&blockers_target_id)))
            .await?;
        if !blockers.is_empty() {
            return Ok(Err(blockers));
        }
        let exit = match self.stop_inner(target_id, state, event_hub).await {
            Ok(exit) => exit,
            Err(StackError::AgentNotRunning) => None,
            Err(err) => return Err(err),
        };
        Ok(Ok(exit))
    }

    async fn stop_inner(
        &self,
        target_id: &str,
        state: &StateHandle,
        event_hub: &EventHub,
    ) -> Result<Option<i32>> {
        // Extract the bridge under the lock and mark Stopping so a parallel
        // start cannot race with our shutdown work.
        let bridge = {
            let mut guard = self.state.lock().await;
            match mem::replace(&mut *guard, AgentState::Stopping) {
                AgentState::Running(bridge) => bridge,
                other => {
                    *guard = other;
                    return Err(StackError::AgentNotRunning);
                }
            }
        };

        // Cancel in-flight prompts before the bridge goes away so they settle as
        // `cancelled` rather than racing the IO loop teardown into an opaque error.
        self.cancel_all_prompts().await;

        let started_at = Instant::now();
        let shutdown_result = bridge.shutdown().await;
        let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

        // Transition to Stopped FIRST, even if shutdown or the DB write failed;
        // otherwise the supervisor stays wedged in `Stopping` forever.
        {
            let mut guard = self.state.lock().await;
            *guard = AgentState::Stopped;
        }
        *self.last_pid.write().await = None;
        *self.loaded_providers.write().await = None;

        // The adapter is gone, so no session can still be attached; demote
        // BEFORE `shutdown_result?` so a messy shutdown cannot skip it.
        demote_sessions_on_agent_teardown(state, target_id, "agent_stopped").await;

        let reaped = shutdown_result?;
        let exit_status = reaped.and_then(|status| status.code());
        let data = json!({
            "target_id": target_id,
            "exit_status": exit_status,
            "signal": reaped
                .as_ref()
                .and_then(crate::runtime::mediation::commands::process::exit_signal),
            "elapsed_ms": elapsed_ms,
        });
        let payload = data.to_string();
        let row = state
            .write(move |store| {
                store.append_agent_lifecycle("agent.stopped", "agent stopped", &payload)
            })
            .await;
        match row {
            Ok(row) => {
                event_hub.publish_agent_event(&row.id, &row.created_at, "agent.stopped", data);
            }
            Err(err) => {
                tracing::warn!(
                    error = %crate::error::report(&err),
                    target_id,
                    "failed to record agent.stopped lifecycle row"
                );
            }
        }

        Ok(exit_status)
    }

    /// Called from `acps serve` between the HTTP server returning and
    /// `ServerLifecycle::stopped`. Best-effort cleanup so we don't leak the
    /// agent process past the daemon. Errors are logged but never returned,
    /// because the serve path must continue to record `server.stopped` even if the
    /// agent teardown was messy.
    pub async fn shutdown_on_serve_exit(
        &self,
        target_id: &str,
        state: &StateHandle,
        event_hub: &EventHub,
    ) {
        let needs_stop = matches!(*self.state.lock().await, AgentState::Running(_));
        if !needs_stop {
            return;
        }
        if let Err(err) = self.stop(target_id, state, event_hub).await {
            tracing::warn!(error = %err, "agent supervisor: shutdown on serve exit failed");
        }
    }

    /// Fork-point dialect of the running agent, from the capability snapshot
    /// the spawn path paired with the catalog entry it launched from.
    pub async fn fork_point_dialect(&self) -> Option<ForkPointDialect> {
        self.capabilities
            .read()
            .await
            .as_ref()
            .and_then(|capabilities| capabilities.fork_point)
    }

    /// Whether the running agent's catalog entry declares `fork_keeps_cursors`.
    pub async fn fork_keeps_cursors(&self) -> bool {
        self.capabilities
            .read()
            .await
            .as_ref()
            .is_some_and(|capabilities| capabilities.fork_keeps_cursors)
    }

    /// Snapshot the supervisor for status handlers.
    pub async fn snapshot(&self) -> AgentSnapshot {
        let state_label = {
            let guard = self.state.lock().await;
            AgentStateLabel::from_state(&guard)
        };
        let capabilities = self.capabilities.read().await.clone();
        let pid = *self.last_pid.read().await;
        let loaded_providers = self.loaded_providers.read().await.clone();
        AgentSnapshot {
            state: state_label,
            latest_capabilities: capabilities,
            pid,
            loaded_providers,
        }
    }

    pub async fn is_running(&self) -> bool {
        matches!(*self.state.lock().await, AgentState::Running(_))
    }

    /// Hand the running adapter `environment`, resolved from `config`, for its later agent
    /// launches. Once it answers, the loaded snapshot is `environment`'s, and an `on-crash`
    /// respawn launches with both.
    pub async fn push_launch_env(
        &self,
        environment: ResolvedAgentEnvironment,
        config: Config,
        request: &LaunchEnvRequest,
    ) -> Result<()> {
        let bridge = self.bridge().await?;
        if !bridge.capabilities().supports_launch_env() {
            return Err(StackError::AgentUnsupportedCapability {
                name: LAUNCH_ENV_METHOD,
            });
        }
        bridge.push_launch_env(request).await?;
        // Under the state lock and only for the process that answered, so a crash respawn takes
        // the whole push or none of it.
        let state = self.state.lock().await;
        if !matches!(&*state, AgentState::Running(current) if Arc::ptr_eq(current, &bridge)) {
            return Err(StackError::AgentNotRunning);
        }
        *self.loaded_providers.write().await = Some(environment.providers.clone());
        *self.respawn_launch.write().await = Some(RespawnLaunch {
            environment,
            config,
        });
        Ok(())
    }

    /// The launch-env overlay names the running adapter was spawned with.
    pub async fn launch_env_overlay_names(&self) -> Result<std::collections::BTreeSet<String>> {
        Ok(self.bridge().await?.launch_env_overlay_names().clone())
    }

    /// Record `environment` for the crash respawn a stopped Agent may be waiting on; `false` once
    /// a launch is under way, since it took the earlier context.
    pub async fn record_respawn_launch(
        &self,
        environment: ResolvedAgentEnvironment,
        config: Config,
    ) -> bool {
        let state = self.state.lock().await;
        if !matches!(&*state, AgentState::Stopped) {
            return false;
        }
        *self.respawn_launch.write().await = Some(RespawnLaunch {
            environment,
            config,
        });
        true
    }

    /// Classify the supervisor for a caller that needs a live bridge and is
    /// willing to spawn one. Waits out an in-flight `Starting` up to
    /// `AGENT_LAZY_START_WAIT`; the state lock is released between polls so
    /// the spawn it is waiting on can make progress.
    pub async fn await_start_readiness(&self) -> AgentStartReadiness {
        let deadline = tokio::time::Instant::now() + AGENT_LAZY_START_WAIT;
        loop {
            if let Some(readiness) = readiness_for_state(&*self.state.lock().await) {
                return readiness;
            }
            if tokio::time::Instant::now() >= deadline {
                return AgentStartReadiness::Unavailable;
            }
            tokio::time::sleep(AGENT_LAZY_START_POLL_INTERVAL).await;
        }
    }

    pub async fn try_begin_update(&self) -> bool {
        let mut guard = self.state.lock().await;
        if matches!(*guard, AgentState::Stopped) {
            *guard = AgentState::Updating;
            true
        } else {
            false
        }
    }

    pub async fn finish_update(&self) {
        let mut guard = self.state.lock().await;
        if matches!(*guard, AgentState::Updating) {
            *guard = AgentState::Stopped;
        }
    }
}

/// Demote every `active` session to `available` after the agent process is
/// gone: nothing can still be attached, so `active` would be a lie the DB's
/// busy predicates act on. Best-effort, since teardown must not fail on it.
pub(crate) async fn demote_sessions_on_agent_teardown(
    state: &StateHandle,
    target_id: &str,
    reason: &str,
) {
    let target_id = target_id.to_owned();
    let payload = json!({ "reason": reason }).to_string();
    let demoted = state
        .write(move |store| {
            let ids = store.reconcile_orphaned_sessions(Some(&target_id))?;
            for session_id in &ids {
                if let Err(err) = store.append_session_event_with_source(
                    session_id,
                    "info",
                    EVENT_KIND_SESSION_AVAILABLE,
                    EVENT_SOURCE_SYSTEM,
                    "session available",
                    &payload,
                ) {
                    tracing::warn!(
                        error = %err,
                        session_id = %session_id,
                        "failed to append session.available event on agent teardown"
                    );
                }
            }
            Ok(())
        })
        .await;
    if let Err(err) = demoted {
        tracing::warn!(error = %err, "failed to demote active sessions on agent teardown");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::agent::acp_bridge::McpSkipReason;

    #[test]
    fn terminal_outcome_classifies_agent_process_failures() {
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Err(StackError::AgentNotRunning)),
            Some("prm_process"),
        );

        assert_eq!(terminal.status, PromptStatus::Errored);
        assert_eq!(
            terminal.failure_class,
            Some(FailureClass::AgentProcess.as_str())
        );
        let event = terminal.session_event.expect("errored event");
        assert_eq!(event.kind, EVENT_KIND_PROMPT_ERRORED);
        assert!(event.payload_json.contains("prm_process"));
    }

    #[test]
    fn only_a_settled_acp_call_replaces_a_stall() {
        assert!(Outcome::Settled(Err(StackError::AgentNotRunning)).replaces_stall());
        assert!(!Outcome::Cancelled.replaces_stall());
    }

    #[test]
    fn stall_resolved_event_carries_the_replacing_outcome() {
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Err(StackError::AgentNotRunning)),
            Some("prm_resolved"),
        );

        let event = terminal.stall_resolved_event("prm_resolved");

        assert_eq!(event.kind, EVENT_KIND_PROMPT_STALL_RESOLVED);
        assert_eq!(event.source, EVENT_SOURCE_SYSTEM);
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(payload["prompt_id"], "prm_resolved");
        assert_eq!(payload["status"], "errored");
        assert_eq!(payload["stop_reason"], serde_json::Value::Null);
        assert_eq!(
            payload["error_code"],
            StackError::AgentNotRunning.error_code()
        );
    }

    #[test]
    fn a_turn_acps_cancels_itself_still_closes_on_prompt_settled() {
        let terminal = build_terminal_outcome_with_prompt_id(Outcome::Cancelled, Some("prm_stop"));
        assert!(terminal.session_event.is_none());

        let event = terminal.settled_event("prm_stop");

        assert_eq!(event.kind, EVENT_KIND_PROMPT_SETTLED);
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(payload["status"], "cancelled");
        assert_eq!(payload["stop_reason"], "cancelled");
        assert_eq!(payload["error_code"], serde_json::Value::Null);
    }

    #[test]
    fn skipped_mcp_servers_are_recorded_only_when_something_was_dropped() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
        store.migrate().expect("migrate");
        store
            .insert_session(NewSessionRecord {
                id: "sess_skip".to_owned(),
                agent_id: "fake".to_owned(),
                cwd: "/tmp/sess_skip".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            })
            .expect("session inserted");

        append_mcp_skipped_event(&store, "sess_skip", &[]).expect("empty skip writes nothing");
        assert!(skipped_events(&store).is_empty());

        append_mcp_skipped_event(
            &store,
            "sess_skip",
            &[SkippedMcpServer {
                name: "linear".to_owned(),
                reason: McpSkipReason::UnadvertisedCapability {
                    capability: "mcpCapabilities.http",
                },
            }],
        )
        .expect("skip recorded");

        let events = skipped_events(&store);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].level, "warn");
        assert!(events[0].payload_json.contains("linear"), "{events:?}");
        assert!(
            events[0].payload_json.contains("mcpCapabilities.http"),
            "{events:?}"
        );
    }

    #[test]
    fn skipped_fork_extensions_name_the_missing_capability() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
        store.migrate().expect("migrate");
        store
            .insert_session(NewSessionRecord {
                id: "sess_side".to_owned(),
                agent_id: "fake".to_owned(),
                cwd: "/tmp/sess_side".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            })
            .expect("session inserted");

        for skip in [FORK_INSTRUCTIONS_SKIP, FORK_TRIM_SKIP] {
            append_fork_extension_skipped_event(&store, "sess_side", &skip).expect("skip recorded");
            let events = store
                .query_events(crate::state::LogFilter {
                    kind: Some(skip.kind),
                    ..crate::state::LogFilter::with_limit(10)
                })
                .expect("query events");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].level, "warn");
            let payload: serde_json::Value =
                serde_json::from_str(&events[0].payload_json).expect("payload is json");
            assert_eq!(
                payload,
                json!({ "session_id": "sess_side", "capability": skip.capability })
            );
        }
    }

    fn skipped_events(store: &StateStore) -> Vec<crate::state::Event> {
        store
            .query_events(crate::state::LogFilter {
                kind: Some(EVENT_KIND_MCP_SESSION_SKIPPED),
                ..crate::state::LogFilter::with_limit(10)
            })
            .expect("query events")
    }

    #[test]
    fn stopped_state_asks_the_caller_to_spawn() {
        assert_eq!(
            readiness_for_state(&AgentState::Stopped),
            Some(AgentStartReadiness::NeedsStart)
        );
    }

    #[test]
    fn operator_driven_transitions_never_become_a_spawn() {
        for state in [AgentState::Stopping, AgentState::Updating] {
            assert_eq!(
                readiness_for_state(&state),
                Some(AgentStartReadiness::Unavailable)
            );
        }
    }

    #[test]
    fn in_flight_start_is_waited_out_rather_than_classified() {
        assert_eq!(readiness_for_state(&AgentState::Starting), None);
    }

    #[tokio::test]
    async fn readiness_waits_for_an_in_flight_start_to_settle() {
        let supervisor = AgentSupervisor::new();
        *supervisor.state.lock().await = AgentState::Starting;
        let state = Arc::clone(&supervisor.state);
        tokio::spawn(async move {
            tokio::time::sleep(AGENT_LAZY_START_POLL_INTERVAL * 2).await;
            *state.lock().await = AgentState::Stopped;
        });

        assert_eq!(
            supervisor.await_start_readiness().await,
            AgentStartReadiness::NeedsStart
        );
    }

    #[test]
    fn inference_failed_event_carries_the_cause() {
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Err(StackError::InferenceRequestFailed {
                status_code: 429,
                reason_category: "rate_limit",
                provider_code: None,
            })),
            Some("prm_rate_limit"),
        );

        let event = terminal.session_event.expect("inference failure event");
        assert_eq!(event.kind, EVENT_KIND_PROMPT_INFERENCE_FAILED);
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(
            payload["cause"],
            "inference endpoint returned 429 (rate_limit)"
        );
        assert_eq!(payload["status_code"], 429);
        assert_eq!(payload["reason_category"], "rate_limit");
        assert!(payload.get("provider_code").is_none());
    }

    #[test]
    fn a_provider_code_reaches_the_event_and_the_persisted_detail() {
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Err(StackError::InferenceRequestFailed {
                status_code: 402,
                reason_category: "client_error",
                provider_code: Some("roam_usage_exhausted"),
            })),
            Some("prm_usage"),
        );

        let event = terminal.session_event.expect("inference failure event");
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(
            payload,
            json!({
                "prompt_id": "prm_usage",
                "status_code": 402,
                "reason_category": "client_error",
                "provider_code": "roam_usage_exhausted",
                "cause": "inference endpoint returned 402 (client_error)",
            })
        );
        let detail: serde_json::Value =
            serde_json::from_str(&terminal.failure_detail_json.expect("failure detail"))
                .expect("detail is json");
        assert_eq!(
            detail,
            json!({
                "status_code": 402,
                "reason_category": "client_error",
                "provider_code": "roam_usage_exhausted",
            })
        );
    }

    #[test]
    fn errored_event_carries_the_cause() {
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Err(StackError::AgentNotRunning)),
            Some("prm_not_running"),
        );

        let event = terminal.session_event.expect("errored event");
        assert_eq!(event.kind, EVENT_KIND_PROMPT_ERRORED);
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(payload["cause"], "agent is not running");
        assert_eq!(payload["error_code"], "agent.not_running");
    }

    #[test]
    fn errored_cause_is_scrubbed_of_local_paths() {
        const LOCAL_PATH: &str = "/home/operator/.local/share/acp-stack/agents/claude-code";
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Err(StackError::AgentInitializeFailed {
                reason: format!("spawn {LOCAL_PATH} failed: No such file or directory"),
            })),
            Some("prm_scrubbed"),
        );

        let event = terminal.session_event.expect("errored event");
        assert!(
            !event.payload_json.contains(LOCAL_PATH),
            "local path leaked into the event payload: {}",
            event.payload_json
        );
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(payload["cause"], "agent failed to initialize");
    }

    #[test]
    fn terminal_outcome_classifies_sqlite_failures() {
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Err(StackError::State(rusqlite::Error::InvalidQuery))),
            Some("prm_sqlite"),
        );

        assert_eq!(terminal.status, PromptStatus::Errored);
        assert_eq!(terminal.failure_class, Some(FailureClass::Sqlite.as_str()));
        assert_eq!(
            terminal.session_event.expect("errored event").kind,
            EVENT_KIND_PROMPT_ERRORED
        );
    }

    fn settled_with_usage(stop_reason: StopReason, usage: serde_json::Value) -> TerminalOutcome {
        let usage = serde_json::from_value(usage).expect("usage json");
        build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Ok(Box::new(
                PromptResponse::new(stop_reason).usage(Some(usage)),
            ))),
            Some("prm_usage"),
        )
    }

    #[test]
    fn usage_event_carries_every_reported_count() {
        let terminal = settled_with_usage(
            StopReason::EndTurn,
            json!({
                "totalTokens": 1500,
                "inputTokens": 200,
                "outputTokens": 300,
                "thoughtTokens": 40,
                "cachedReadTokens": 900,
                "cachedWriteTokens": 100,
            }),
        );

        assert_eq!(terminal.status, PromptStatus::Completed);
        let event = terminal.session_event.expect("usage event");
        assert_eq!(event.kind, EVENT_KIND_PROMPT_USAGE_REPORTED);
        assert_eq!(event.level, "info");
        assert_eq!(event.source, EVENT_SOURCE_ACP);
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(
            payload,
            json!({
                "prompt_id": "prm_usage",
                "total_tokens": 1500,
                "input_tokens": 200,
                "output_tokens": 300,
                "thought_tokens": 40,
                "cached_read_tokens": 900,
                "cached_write_tokens": 100,
            })
        );
    }

    #[test]
    fn usage_event_omits_counts_the_agent_left_out() {
        let terminal = settled_with_usage(
            StopReason::EndTurn,
            json!({ "totalTokens": 500, "inputTokens": 200, "outputTokens": 300 }),
        );

        let event = terminal.session_event.expect("usage event");
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).expect("payload is json");
        assert_eq!(
            payload,
            json!({
                "prompt_id": "prm_usage",
                "total_tokens": 500,
                "input_tokens": 200,
                "output_tokens": 300,
            })
        );
    }

    #[test]
    fn cancelled_turn_keeps_its_usage() {
        let terminal = settled_with_usage(
            StopReason::Cancelled,
            json!({ "totalTokens": 50, "inputTokens": 20, "outputTokens": 30 }),
        );

        assert_eq!(terminal.status, PromptStatus::Cancelled);
        assert_eq!(
            terminal.session_event.expect("usage event").kind,
            EVENT_KIND_PROMPT_USAGE_REPORTED
        );
    }

    #[test]
    fn settled_turn_without_usage_writes_no_event() {
        let terminal = build_terminal_outcome_with_prompt_id(
            Outcome::Settled(Ok(Box::new(PromptResponse::new(StopReason::EndTurn)))),
            Some("prm_no_usage"),
        );

        assert_eq!(terminal.status, PromptStatus::Completed);
        assert!(terminal.session_event.is_none());
    }
}
