//! HTTP API surface: `/v1/*` routes behind `authenticate` plus a per-route
//! `require_tier` gate. Tiering is strict: admin keys are NOT accepted on
//! session-tier routes (see `docs/specs/security.md`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware;
use axum::routing::{get, post, put};
use dashmap::DashMap;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};

use super::auth::{
    authenticate, enforce_http_origin, ensure_envelope, log_api_request, log_error_response,
    require_admin, require_session, screen_request_id, track_active_requests,
};
use super::routes::agent::agent_launch_env_put_handler;
use super::routes::agent::{
    agent_capabilities_handler, agent_config_options_handler, agent_install_handler,
    agent_restart_blockers_handler, agent_restart_handler, agent_start_handler, agent_stop_handler,
    agent_switch_handler, agent_update_handler, agent_update_status_handler,
    array_agent_capabilities_handler, array_agent_install_handler, array_agent_restart_handler,
    array_agent_start_handler, array_agent_stop_handler, array_status_handler,
};
use super::routes::auth::{auth_local_session_access_handler, auth_regenerate_session_key_handler};
use super::routes::commands::{
    commands_cancel_handler, commands_get_handler, commands_list_handler, commands_output_handler,
    commands_submit_handler,
};
use super::routes::config::{
    config_export_handler, config_import_handler, config_validate_handler, secrets_delete_handler,
    secrets_list_handler, secrets_set_handler,
};
use super::routes::deps::{
    deps_apply_handler, deps_apply_run_get_handler, deps_apply_run_latest_handler,
    deps_apply_runs_handler, deps_check_handler, deps_get_handler,
};
use super::routes::extensions::extension_managed_state_apply_handler;
use super::routes::installer::installer_runs_handler;
use super::routes::logs::{
    logs_commands_handler, logs_events_handler, logs_permissions_handler, logs_security_handler,
    logs_sessions_handler,
};
use super::routes::metrics::metrics_summary_handler;
use super::routes::native_config::{
    native_config_cancel_handler, native_config_import_handler, native_config_inspect_handler,
    native_config_status_handler,
};
use super::routes::permissions::{
    permissions_approve_handler, permissions_deny_handler, permissions_get_handler,
    permissions_pending_handler,
};
use super::routes::providers::{models_handler, providers_handler};
use super::routes::security::{
    security_check_handler, security_history_handler, security_history_show_handler,
};
use super::routes::sessions::{
    sessions_annotation_handler, sessions_cancel_handler, sessions_change_feed_handler,
    sessions_changes_handler, sessions_close_handler, sessions_commands_handler,
    sessions_commands_run_handler, sessions_config_options_handler,
    sessions_config_options_set_handler, sessions_create_handler, sessions_delete_handler,
    sessions_detach_handler, sessions_events_handler, sessions_fork_handler, sessions_get_handler,
    sessions_list_handler, sessions_load_handler, sessions_native_file_get_handler,
    sessions_native_file_import_handler, sessions_prompt_handler, sessions_prompt_status_handler,
    sessions_resume_handler, sessions_snapshot_handler, sessions_status_handler,
};
use super::routes::skills::{
    skills_add_handler, skills_catalog_handler, skills_list_handler, skills_remove_handler,
    skills_source_add_handler, skills_source_get_handler, skills_source_remove_handler,
};
use super::routes::status::{
    health_live_handler, health_ready_handler, status_agent_handler, status_connections_handler,
    status_handler,
};
use super::routes::workspace::{
    files_content_get_handler, files_content_put_handler, files_delete_handler,
    files_download_handler, files_list_handler, files_upload_handler, workspace_metadata_handler,
};
use super::routes::ws::{
    ws_connections_handler, ws_disconnect_connections_handler, ws_disconnect_sessions_handler,
    ws_sessions_handler,
};
use super::ws::ws_handler;
use crate::auth::{AuthVerifierSet, KeyKind};
use crate::config::{AgentConfig, Config, IMPORT_REQUEST_SIZE_LIMIT, LocalSessionAuth};
use crate::error::{Result, StackError};
use crate::events::EventHub;
use crate::fs_util::{ExclusiveFileLock, StampedCache, acquire_agent_config_mutation_file_lock};
use crate::runtime::agent::model_catalog::AgentModelCatalogManager;
use crate::runtime::agent::session_changes::SessionChangesHandle;
use crate::runtime::agent::supervisor::AgentSupervisor;
use crate::runtime::install::agent_registry::RegistryCatalog;
use crate::runtime::mediation::commands::CommandGateway;
use crate::runtime::mediation::permissions::PermissionService;
use crate::secrets::SecretStore;
use crate::state::{StateHandle, StateStore};

// === CONSTANTS ===

/// How long shutdown waits for response bodies still streaming once every handler has returned.
const SHUTDOWN_BODY_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
/// How often shutdown checks whether every handler has returned.
const SHUTDOWN_HANDLER_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Shared handler/middleware state. Cheap to clone (Arc-only inside).
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// Mutable agent-block cache, so an agent config migration needs no daemon restart.
    pub live_agent_config: Arc<TokioMutex<crate::config::AgentConfig>>,
    pub effective_bind: Arc<String>,
    pub runtime_paths: Arc<RuntimePaths>,
    pub state: StateHandle,
    pub auth_verifiers: Arc<TokioRwLock<AuthVerifierSet>>,
    pub local_session_auth: Arc<TokioRwLock<LocalSessionAuth>>,
    pub(crate) array_enabled: Arc<AtomicBool>,
    pub max_request_bytes: usize,
    pub active_requests: Arc<AtomicU64>,
    pub agent_supervisor: Arc<AgentSupervisor>,
    pub model_catalog: Arc<AgentModelCatalogManager>,
    pub(crate) agent_targets: Arc<AgentTargetRegistry>,
    pub(crate) queued_agent_restarts: Arc<DashMap<String, ()>>,
    pub(crate) native_config_imports:
        Arc<TokioMutex<crate::runtime::agent::native_config_import::NativeConfigImportState>>,
    pub(crate) native_config_mutation_lock: Arc<TokioMutex<()>>,
    /// Serializes `/v1/deps/apply` against itself without holding the shared `state`
    /// mutex, which a minutes-long apply must not park.
    pub(crate) deps_apply_lock: Arc<TokioMutex<()>>,
    pub(crate) session_changes: SessionChangesHandle,
    pub(crate) runtime_config: Arc<StampedCache<Config>>,
    pub(crate) secrets: SecretsCache,
    pub event_hub: EventHub,
    pub commands: CommandGateway,
    pub permissions: PermissionService,
    pub auth_failure_blocker: Arc<crate::http_hardening::AuthFailureBlocker>,
    pub rate_limiter: Arc<crate::http_hardening::RateLimiter>,
    pub ws_registry: Arc<super::ws_registry::WsRegistry>,
    /// Outcome of the startup Node.js ensure; `Unmanaged` unless `acps serve` runs one.
    pub node_runtime: crate::runtime::node_runtime::NodeRuntimeState,
    /// Cancelled when graceful shutdown starts, so unbounded response bodies end at their next
    /// read.
    pub shutdown: CancellationToken,
}

pub(crate) struct AgentConfigMutationGuard {
    _local: tokio::sync::OwnedMutexGuard<()>,
    _process: ExclusiveFileLock,
}

#[derive(Clone)]
pub(crate) struct AgentTargetRuntime {
    pub(crate) target_id: String,
    pub(crate) live_agent_config: Arc<TokioMutex<AgentConfig>>,
    pub(crate) supervisor: Arc<AgentSupervisor>,
}

pub(crate) struct AgentTargetRegistry {
    primary: AgentTargetRuntime,
    targets: DashMap<String, AgentTargetRuntime>,
}

impl AgentTargetRegistry {
    fn from_config(config: &Config) -> Self {
        let targets = DashMap::with_capacity(config.array.targets.len());
        for target in &config.array.targets {
            targets.insert(
                target.id.clone(),
                AgentTargetRuntime {
                    target_id: target.id.clone(),
                    live_agent_config: Arc::new(TokioMutex::new(target.agent.clone())),
                    supervisor: Arc::new(AgentSupervisor::new()),
                },
            );
        }
        let primary = match targets
            .get(&config.array.primary_target)
            .map(|target| target.value().clone())
        {
            Some(primary) => primary,
            None => {
                tracing::error!(
                    target_id = %config.array.primary_target,
                    "validated config lost its primary Array target before AppState construction"
                );
                let runtime = AgentTargetRuntime {
                    target_id: config.array.primary_target.clone(),
                    live_agent_config: Arc::new(TokioMutex::new(config.agent.clone())),
                    supervisor: Arc::new(AgentSupervisor::new()),
                };
                targets.insert(config.array.primary_target.clone(), runtime.clone());
                runtime
            }
        };
        Self { primary, targets }
    }

    pub(crate) fn primary(&self) -> AgentTargetRuntime {
        self.primary.clone()
    }

    pub(crate) fn target(&self, target_id: &str) -> Result<AgentTargetRuntime> {
        self.targets
            .get(target_id)
            .map(|target| target.value().clone())
            .ok_or_else(|| StackError::InvalidParam {
                field: "target",
                reason: format!("unknown Array target `{target_id}`"),
            })
    }

    pub(crate) fn targets(&self) -> Vec<AgentTargetRuntime> {
        self.targets
            .iter()
            .map(|target| target.value().clone())
            .collect()
    }

    pub(crate) fn sync_targets_from_config(&self, config: &Config) {
        for target in &config.array.targets {
            if self.targets.contains_key(&target.id) {
                continue;
            }
            self.targets.insert(
                target.id.clone(),
                AgentTargetRuntime {
                    target_id: target.id.clone(),
                    live_agent_config: Arc::new(TokioMutex::new(target.agent.clone())),
                    supervisor: Arc::new(AgentSupervisor::new()),
                },
            );
        }
    }
}

#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub config_path: PathBuf,
    pub state_path: PathBuf,
    /// Resolved once at daemon boot; routes read this instead of the process env so an in-process
    /// test server never touches the developer's real HOME.
    pub home: PathBuf,
}

impl RuntimePaths {
    pub fn new(config_path: PathBuf, state_path: PathBuf, home: PathBuf) -> Self {
        Self {
            config_path,
            state_path,
            home,
        }
    }

    pub fn model_catalog_cache_path(&self) -> PathBuf {
        AgentModelCatalogManager::cache_path_for_state_path(&self.state_path)
    }

    /// Only the runtime-paths-less `AppState` constructors use this, and those exist for tests:
    /// the state file's directory doubles as HOME so nothing resolves the process env.
    fn from_state_defaults(state: &StateStore) -> Self {
        let state_path = state.path().to_path_buf();
        let home = state_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let config_path = crate::config::default_config_path()
            .unwrap_or_else(|_| PathBuf::from(".config/acp-stack/acps-config.toml"));
        Self::new(config_path, state_path, home)
    }
}

impl AppState {
    pub(crate) async fn lock_agent_config_mutation(&self) -> Result<AgentConfigMutationGuard> {
        let local = self.native_config_mutation_lock.clone().lock_owned().await;
        let config_path = self.runtime_paths.config_path.clone();
        let process = tokio::task::spawn_blocking(move || {
            acquire_agent_config_mutation_file_lock(&config_path)
        })
        .await
        .map_err(|error| crate::error::native_config_lock_task_failed(&error))??;
        Ok(AgentConfigMutationGuard {
            _local: local,
            _process: process,
        })
    }

    /// Resolve the `events.source` label from the request's tier tag; `KeyKind::Local`
    /// is the only writer of `EVENT_SOURCE_LOCAL`.
    pub fn event_source_for(kind: Option<KeyKind>) -> &'static str {
        match kind {
            Some(KeyKind::Local) => crate::state::EVENT_SOURCE_LOCAL,
            _ => crate::state::EVENT_SOURCE_API,
        }
    }

    pub async fn local_session_auth(&self) -> LocalSessionAuth {
        *self.local_session_auth.read().await
    }

    pub async fn set_local_session_auth(&self, value: LocalSessionAuth) {
        *self.local_session_auth.write().await = value;
    }

    /// The on-disk config, reloaded only when one of its files changed since the last read.
    pub(crate) fn live_config(&self) -> Result<Config> {
        self.runtime_config.get_or_load(|| {
            load_runtime_config_from_disk(&self.runtime_paths.config_path, &self.runtime_paths.home)
        })
    }

    pub(crate) async fn refresh_array_runtime_from_disk(&self) -> Result<Config> {
        let config = self.live_config()?;
        self.agent_targets.sync_targets_from_config(&config);
        self.array_enabled
            .store(config.array.enabled, Ordering::Relaxed);
        Ok(config)
    }

    pub(crate) async fn default_target_id(&self) -> Result<String> {
        let config = self.refresh_array_runtime_from_disk().await?;
        Ok(config.array.primary_target)
    }

    pub(crate) async fn default_agent_target(&self) -> Result<(Config, AgentTargetRuntime)> {
        let config = self.refresh_array_runtime_from_disk().await?;
        let target = self.agent_target(&config.array.primary_target)?;
        Ok((config, target))
    }

    pub(crate) fn agent_target(&self, target_id: &str) -> Result<AgentTargetRuntime> {
        self.agent_targets.target(target_id)
    }

    pub(crate) async fn session_agent_target(
        &self,
        target_id: Option<&str>,
    ) -> Result<AgentTargetRuntime> {
        let config = self.refresh_array_runtime_from_disk().await?;
        let resolved = target_id.unwrap_or(config.array.primary_target.as_str());
        if !config.array.enabled && resolved != config.array.primary_target {
            return Err(StackError::InvalidParam {
                field: "target",
                reason: format!(
                    "Array mode is off; only default target `{}` is active",
                    config.array.primary_target
                ),
            });
        }
        self.agent_target(resolved)
    }

    /// Resolve a session's stored target for a terminal wind-down op (cancel/close),
    /// skipping the Array-enabled gate so `acps array off` cannot strand a session
    /// opened against a secondary target. Driving ops keep using the gated path.
    pub(crate) async fn existing_session_target(
        &self,
        target_id: &str,
    ) -> Result<AgentTargetRuntime> {
        self.refresh_array_runtime_from_disk().await?;
        self.agent_target(target_id)
    }
}

impl AppState {
    /// Build app state from already-resolved config + state + auth secrets.
    pub fn new(
        config: Config,
        state: StateStore,
        session_key: String,
        admin_key: String,
    ) -> Result<Self> {
        let effective_bind = config.api.bind.clone();
        Self::with_effective_bind(config, state, session_key, admin_key, effective_bind)
    }

    /// Build app state with the actual listener address, which `acps serve --bind` can
    /// override for one run; security checks must inspect the effective listener.
    pub fn with_effective_bind(
        config: Config,
        state: StateStore,
        session_key: String,
        admin_key: String,
        effective_bind: String,
    ) -> Result<Self> {
        let runtime_paths = RuntimePaths::from_state_defaults(&state);
        Self::with_effective_bind_and_runtime_paths(
            config,
            state,
            session_key,
            admin_key,
            effective_bind,
            runtime_paths,
        )
    }

    pub fn with_effective_bind_and_runtime_paths(
        config: Config,
        state: StateStore,
        session_key: String,
        admin_key: String,
        effective_bind: String,
        runtime_paths: RuntimePaths,
    ) -> Result<Self> {
        let auth_verifiers = AuthVerifierSet::create(&session_key, &admin_key);
        Self::with_auth_verifiers_and_runtime_paths(
            config,
            state,
            auth_verifiers,
            effective_bind,
            runtime_paths,
        )
    }

    pub fn with_auth_verifiers_and_runtime_paths(
        mut config: Config,
        mut state: StateStore,
        auth_verifiers: AuthVerifierSet,
        effective_bind: String,
        runtime_paths: RuntimePaths,
    ) -> Result<Self> {
        if let Some(primary) = config.array.primary_target_mut() {
            primary.agent = config.agent.clone();
        }
        // Resolved once here so every handler reading `config.agent.adapter` agrees.
        // Non-fatal: an agent unknown to the registry simply has no adapter metadata.
        populate_agent_adapter_from_active_registry(&mut config, &runtime_paths.home);
        let api_cap = config.api.max_request_bytes;
        let security_cap = config.security.http.max_request_bytes;
        let cap = api_cap.min(security_cap);
        let event_hub = EventHub::new();
        // Attached here so every `append_event` write also fans out on the `logs`
        // topic; CLI tools that open the store outside the daemon leave it unattached.
        state.attach_event_hub(event_hub.clone());
        let max_request_bytes = usize::try_from(cap).unwrap_or(usize::MAX);
        let config_arc = Arc::new(config);
        let state_handle = StateHandle::start(state)?;
        let permissions = PermissionService::new(
            state_handle.clone(),
            event_hub.clone(),
            config_arc.permissions.effective_request_timeout(),
            config_arc.permissions.effective_timeout_action(),
            config_arc.permissions.effective_acp_prompt_action(),
        );
        let commands = CommandGateway::new(
            state_handle.clone(),
            event_hub.clone(),
            config_arc.clone(),
            permissions.clone(),
            runtime_paths.home.clone(),
        );
        let auth_failure_blocker = Arc::new(
            crate::http_hardening::AuthFailureBlocker::from_config(&config_arc.security.http),
        );
        let rate_limiter = Arc::new(crate::http_hardening::RateLimiter::from_config(
            &config_arc.security.http,
        ));
        let ws_registry = Arc::new(super::ws_registry::WsRegistry::default());
        let agent_targets = Arc::new(AgentTargetRegistry::from_config(&config_arc));
        let primary_agent_target = agent_targets.primary();
        let live_agent_config = primary_agent_target.live_agent_config.clone();
        let model_catalog = Arc::new(AgentModelCatalogManager::new(
            runtime_paths.model_catalog_cache_path(),
        ));
        let local_session_auth = Arc::new(TokioRwLock::new(config_arc.local.session_auth));
        let array_enabled = Arc::new(AtomicBool::new(config_arc.array.enabled));
        let runtime_config = Arc::new(StampedCache::new(runtime_config_paths(&runtime_paths)));
        let secrets = SecretsCache::new(&runtime_paths.home);
        Ok(Self {
            config: config_arc,
            live_agent_config,
            effective_bind: Arc::new(effective_bind),
            runtime_paths: Arc::new(runtime_paths),
            state: state_handle,
            auth_verifiers: Arc::new(TokioRwLock::new(auth_verifiers)),
            local_session_auth,
            array_enabled,
            max_request_bytes,
            active_requests: Arc::new(AtomicU64::new(0)),
            agent_supervisor: primary_agent_target.supervisor.clone(),
            model_catalog,
            agent_targets,
            queued_agent_restarts: Arc::new(DashMap::new()),
            native_config_imports: Arc::new(TokioMutex::new(
                crate::runtime::agent::native_config_import::NativeConfigImportState::default(),
            )),
            native_config_mutation_lock: Arc::new(TokioMutex::new(())),
            deps_apply_lock: Arc::new(TokioMutex::new(())),
            session_changes: SessionChangesHandle::new(),
            runtime_config,
            secrets,
            event_hub,
            commands,
            permissions,
            auth_failure_blocker,
            rate_limiter,
            ws_registry,
            node_runtime: crate::runtime::node_runtime::NodeRuntimeState::default(),
            shutdown: CancellationToken::new(),
        })
    }
}

/// Registry load for callers that carry a resolved HOME (every `AppState`-backed
/// route, via `state.runtime_paths.home`).
pub(crate) fn load_active_registry_for_home(home: &Path) -> Result<RegistryCatalog> {
    RegistryCatalog::load_with_override(&registry_override_path(home))
}

/// Fresh config read from disk with registry-derived adapter metadata filled
/// in. This is the read half of `refresh_array_runtime_from_disk`, shared with
/// the bootstrap init server, which serves `GET /v1/models` without an
/// `AppState`.
pub(crate) fn load_runtime_config_from_disk(config_path: &Path, home: &Path) -> Result<Config> {
    let mut config = crate::config::load_for_runtime_reload(config_path)?;
    populate_agent_adapter_from_active_registry(&mut config, home);
    Ok(config)
}

/// Every file `load_runtime_config_from_disk` reads, so an edit to any of them
/// reloads the cached config.
fn runtime_config_paths(runtime_paths: &RuntimePaths) -> Vec<PathBuf> {
    let mut paths = vec![
        runtime_paths.config_path.clone(),
        registry_override_path(&runtime_paths.home),
    ];
    // The path itself, present or not: the loader checks for the file on every load.
    paths.extend(crate::dev_gates::fixture_path(
        crate::dev_gates::DEV_PLACEBO_REGISTRY_ENV,
    ));
    paths
}

/// The decrypted secret store, reused until the age key or the ciphertext
/// changes on disk. Each reload repeats `SecretStore::open`'s permission repair
/// and redaction registration.
#[derive(Clone)]
pub(crate) struct SecretsCache {
    home: PathBuf,
    store: Arc<StampedCache<Arc<SecretStore>>>,
}

impl SecretsCache {
    fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            store: Arc::new(StampedCache::new(vec![
                crate::secrets::age_key_path(home),
                crate::secrets::secret_store_path(home),
            ])),
        }
    }

    pub(crate) fn open(&self) -> Result<Arc<SecretStore>> {
        self.store
            .get_or_load(|| SecretStore::open(&self.home).map(Arc::new))
    }
}

fn populate_agent_adapter_from_active_registry(config: &mut Config, home: &Path) {
    match load_active_registry_for_home(home) {
        Ok(registry) => populate_agent_adapter_from_registry(config, &registry),
        Err(error) => tracing::warn!(
            error = %crate::error::report(&error),
            path = %registry_override_path(home).display(),
            "agent registry load failed; agents carry no adapter metadata"
        ),
    }
}

fn registry_override_path(home: &Path) -> PathBuf {
    crate::runtime::install::operator_registry_override(home)
}

pub(crate) fn populate_agent_adapter_from_registry(
    config: &mut Config,
    registry: &RegistryCatalog,
) {
    for target in &mut config.array.targets {
        populate_agent_adapter(&mut target.agent, registry);
    }
    if let Some(primary) = config.array.primary_target() {
        config.agent = primary.agent.clone();
    }
}

fn populate_agent_adapter(agent: &mut AgentConfig, registry: &RegistryCatalog) {
    let Some(entry) = registry.lookup(&agent.id) else {
        return;
    };
    // An operator `[agent.adapter_override]` turns the effective entry adapter-kind,
    // so overridden native agents surface adapter metadata too.
    let entry =
        match crate::runtime::install::agent_registry::effective_registry_entry(entry, agent) {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    agent = %agent.id,
                    error = %crate::error::report(&error),
                    "skipping adapter metadata population"
                );
                return;
            }
        };
    if matches!(
        entry.kind,
        crate::runtime::install::agent_registry::RegistryKind::Adapter
    ) && let (Some(harness), Some(adapter)) = (&entry.harness, &entry.adapter)
    {
        agent.adapter = Some(crate::config::AgentAdapterConfig {
            id: adapter.id.clone(),
            name: entry.name.clone(),
            upstream_agent: harness.id.clone(),
            source_url: adapter.github.as_deref().and_then(|github| {
                crate::runtime::install::agent_registry::github_url_from_value(
                    &entry.id,
                    "adapter.github",
                    github,
                )
                .inspect_err(|error| {
                    tracing::warn!(
                        agent = %agent.id,
                        error = %crate::error::report(error),
                        "registry adapter.github is invalid; omitting the adapter source URL"
                    );
                })
                .ok()
            }),
        });
    }
}

/// Build the application router.
pub fn build_router(state: AppState) -> Router {
    let limit = state.max_request_bytes;

    // `require_session` sits outside the body limit, so a wrong-tier key is rejected
    // (and `auth.wrong_kind` logged) before an oversized body is ever inspected.
    let session_routes = Router::new()
        .route("/v1/status", get(status_handler))
        .route("/v1/status/agent", get(status_agent_handler))
        // Documented under both the Status API and the Agent API.
        .route("/v1/agent/status", get(status_agent_handler))
        .route("/v1/status/connections", get(status_connections_handler))
        .route("/v1/health/live", get(health_live_handler))
        .route("/v1/health/ready", get(health_ready_handler))
        .route("/v1/config/export", get(config_export_handler))
        .route("/v1/config/validate", post(config_validate_handler))
        .route("/v1/agent/capabilities", get(agent_capabilities_handler))
        .route(
            "/v1/agent/config-options",
            get(agent_config_options_handler),
        )
        .route("/v1/agent/update/status", get(agent_update_status_handler))
        .route("/v1/agent/skills", get(skills_list_handler))
        .route("/v1/agent/skills/catalog", get(skills_catalog_handler))
        .route("/v1/agent/skills/source", get(skills_source_get_handler))
        .route("/v1/array/status", get(array_status_handler))
        .route(
            "/v1/array/targets/{target_id}/capabilities",
            get(array_agent_capabilities_handler),
        )
        .route("/v1/logs/events", get(logs_events_handler))
        .route("/v1/logs/commands", get(logs_commands_handler))
        .route("/v1/logs/permissions", get(logs_permissions_handler))
        .route("/v1/logs/security", get(logs_security_handler))
        .route("/v1/logs/sessions", get(logs_sessions_handler))
        .route("/v1/metrics/summary", get(metrics_summary_handler))
        // Session-tier read like the other observability surfaces: step metadata
        // only, never log contents.
        .route("/v1/installer/runs", get(installer_runs_handler))
        .route("/v1/ws", get(ws_handler))
        .route("/v1/ws/connections", get(ws_connections_handler))
        .route("/v1/ws/sessions", get(ws_sessions_handler))
        .route(
            "/v1/sessions",
            get(sessions_list_handler).post(sessions_create_handler),
        )
        .route("/v1/sessions/-/status", get(sessions_status_handler))
        .route("/v1/sessions/-/changes", get(sessions_change_feed_handler))
        .route(
            "/v1/sessions/-/annotations",
            post(sessions_annotation_handler),
        )
        .route(
            "/v1/sessions/native-files",
            post(sessions_native_file_import_handler),
        )
        .route(
            "/v1/sessions/{id}",
            get(sessions_get_handler).delete(sessions_close_handler),
        )
        .route("/v1/sessions/{id}/load", post(sessions_load_handler))
        .route(
            "/v1/sessions/{id}/native-file",
            get(sessions_native_file_get_handler),
        )
        .route("/v1/sessions/{id}/resume", post(sessions_resume_handler))
        .route("/v1/sessions/{id}/fork", post(sessions_fork_handler))
        .route("/v1/sessions/{id}/prompt", post(sessions_prompt_handler))
        .route(
            "/v1/sessions/{id}/commands",
            get(sessions_commands_handler).post(sessions_commands_run_handler),
        )
        .route(
            "/v1/sessions/{id}/config-options",
            get(sessions_config_options_handler).post(sessions_config_options_set_handler),
        )
        .route("/v1/sessions/{id}/cancel", post(sessions_cancel_handler))
        .route("/v1/sessions/{id}/detach", post(sessions_detach_handler))
        .route("/v1/sessions/{id}/delete", post(sessions_delete_handler))
        .route(
            "/v1/sessions/{id}/prompts/{prompt_id}",
            get(sessions_prompt_status_handler),
        )
        .route("/v1/sessions/{id}/events", get(sessions_events_handler))
        .route("/v1/sessions/{id}/changes", get(sessions_changes_handler))
        .route("/v1/sessions/{id}/snapshot", get(sessions_snapshot_handler))
        .route("/v1/workspace", get(workspace_metadata_handler))
        .route(
            "/v1/files",
            get(files_list_handler).delete(files_delete_handler),
        )
        .route(
            "/v1/files/content",
            get(files_content_get_handler).put(files_content_put_handler),
        )
        .route("/v1/files/download", get(files_download_handler))
        .route(
            "/v1/commands",
            get(commands_list_handler).post(commands_submit_handler),
        )
        .route("/v1/commands/{id}", get(commands_get_handler))
        .route("/v1/commands/{id}/output", get(commands_output_handler))
        .route("/v1/commands/{id}/cancel", post(commands_cancel_handler))
        .route("/v1/deps", get(deps_get_handler))
        .route("/v1/deps/check", post(deps_check_handler))
        .route("/v1/deps/apply/runs", get(deps_apply_runs_handler))
        .route(
            "/v1/deps/apply/runs/latest",
            get(deps_apply_run_latest_handler),
        )
        .route(
            "/v1/deps/apply/runs/{apply_run_id}",
            get(deps_apply_run_get_handler),
        )
        .route("/v1/providers", get(providers_handler))
        .route("/v1/models", get(models_handler))
        .route("/v1/permissions/pending", get(permissions_pending_handler))
        .route("/v1/permissions/{id}", get(permissions_get_handler))
        .route(
            "/v1/permissions/{id}/approve",
            post(permissions_approve_handler),
        )
        .route("/v1/permissions/{id}/deny", post(permissions_deny_handler))
        .layer(RequestBodyLimitLayer::new(limit))
        // Axum's per-extractor default (2 MiB) would silently cap handlers below the
        // configured limit; disabled so `RequestBodyLimitLayer` is the sole gatekeeper.
        .layer(DefaultBodyLimit::disable())
        // Added after the body limit layers, which wrap only earlier routes: an upload streams
        // up to `workspace.max_upload_bytes` and enforces that cap itself.
        .route("/v1/files/upload", post(files_upload_handler))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_session,
        ));

    let admin_routes = Router::new()
        .route(
            "/v1/admin/extensions/{name}/apply",
            post(extension_managed_state_apply_handler),
        )
        .route("/v1/security/check", get(security_check_handler))
        .route("/v1/security/history", get(security_history_handler))
        .route(
            "/v1/security/history/{run_id}",
            get(security_history_show_handler),
        )
        .route(
            "/v1/ws/connections/disconnect",
            post(ws_disconnect_connections_handler),
        )
        .route(
            "/v1/ws/sessions/disconnect",
            post(ws_disconnect_sessions_handler),
        )
        .route("/v1/agent/install", post(agent_install_handler))
        .route("/v1/agent/update", post(agent_update_handler))
        .route("/v1/agent/start", post(agent_start_handler))
        .route("/v1/agent/stop", post(agent_stop_handler))
        .route("/v1/agent/restart", post(agent_restart_handler))
        .route(
            "/v1/agent/restart-blockers",
            get(agent_restart_blockers_handler),
        )
        .route("/v1/agent/switch", post(agent_switch_handler))
        .route("/v1/agent/launch-env", put(agent_launch_env_put_handler))
        .route("/v1/agent/skills/add", post(skills_add_handler))
        .route("/v1/agent/skills/remove", post(skills_remove_handler))
        .route(
            "/v1/agent/skills/sources/add",
            post(skills_source_add_handler),
        )
        .route(
            "/v1/agent/skills/sources/remove",
            post(skills_source_remove_handler),
        )
        .route(
            "/v1/agent/config/native/inspect",
            post(native_config_inspect_handler)
                .layer(RequestBodyLimitLayer::new(IMPORT_REQUEST_SIZE_LIMIT)),
        )
        .route(
            "/v1/agent/config/native/import",
            post(native_config_import_handler),
        )
        .route(
            "/v1/agent/config/native/import/{operation_id}",
            get(native_config_status_handler),
        )
        .route(
            "/v1/agent/config/native/import/{operation_id}/cancel",
            post(native_config_cancel_handler),
        )
        .route(
            "/v1/array/targets/{target_id}/install",
            post(array_agent_install_handler),
        )
        .route(
            "/v1/array/targets/{target_id}/start",
            post(array_agent_start_handler),
        )
        .route(
            "/v1/array/targets/{target_id}/stop",
            post(array_agent_stop_handler),
        )
        .route(
            "/v1/array/targets/{target_id}/restart",
            post(array_agent_restart_handler),
        )
        .route("/v1/deps/apply", post(deps_apply_handler))
        .route(
            "/v1/auth/session-key/regenerate",
            post(auth_regenerate_session_key_handler),
        )
        .route(
            "/v1/auth/local-session-access",
            put(auth_local_session_access_handler),
        )
        .route("/v1/config/import", post(config_import_handler))
        .route(
            "/v1/secrets",
            get(secrets_list_handler).post(secrets_set_handler),
        )
        .route(
            "/v1/secrets/{name}",
            axum::routing::delete(secrets_delete_handler),
        )
        .layer(RequestBodyLimitLayer::new(limit))
        .layer(DefaultBodyLimit::disable())
        .route_layer(middleware::from_fn_with_state(state.clone(), require_admin));

    let cors_layer = crate::http_hardening::build_cors_layer(&state.config.security.http);

    let mut router = Router::new()
        .merge(session_routes)
        .merge(admin_routes)
        // Sits INSIDE `authenticate` so it can read the resolved `KeyKind` extension.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            log_api_request,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), authenticate));
    if let Some(cors) = cors_layer {
        router = router.layer(cors).layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_http_origin,
        ));
    }
    router
        .layer(middleware::from_fn(log_error_response))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            track_active_requests,
        ))
        // Rewraps framework-generated rejections (413/400/404) so every error response
        // carries the documented envelope shape.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            ensure_envelope,
        ))
        // Outermost: a caller's id is screened, then the id is set before any inner layer logs
        // and echoed on every response.
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(middleware::from_fn(screen_request_id))
        .with_state(state)
}

/// Drive the HTTP server on an already-bound listener until graceful shutdown.
pub async fn serve(state: AppState, listener: TcpListener) -> Result<()> {
    let shutdown = state.shutdown.clone();
    let active_requests = state.active_requests.clone();
    let app = build_router(state);
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(graceful_shutdown(shutdown.clone()));
    serve_until_drained(server.into_future(), shutdown, active_requests).await
}

/// Drive `server` until its graceful shutdown completes. After `shutdown` is cancelled, handlers
/// still running get unlimited time to return their response head, as they always have; only
/// connections left streaming a body after that get [`SHUTDOWN_BODY_DRAIN_TIMEOUT`], because a
/// client that stopped reading never lets the body observe `shutdown`.
pub(crate) async fn serve_until_drained(
    server: impl Future<Output = std::io::Result<()>>,
    shutdown: CancellationToken,
    active_requests: Arc<AtomicU64>,
) -> Result<()> {
    let mut server = std::pin::pin!(server);
    tokio::select! {
        result = &mut server => return result.map_err(|source| StackError::ServeIo { source }),
        () = shutdown.cancelled() => {}
    }
    let drain_deadline = async {
        while active_requests.load(Ordering::Relaxed) > 0 {
            tokio::time::sleep(SHUTDOWN_HANDLER_POLL_INTERVAL).await;
        }
        tokio::time::sleep(SHUTDOWN_BODY_DRAIN_TIMEOUT).await;
    };
    tokio::select! {
        result = &mut server => result.map_err(|source| StackError::ServeIo { source }),
        () = drain_deadline => {
            tracing::warn!(
                timeout_secs = SHUTDOWN_BODY_DRAIN_TIMEOUT.as_secs(),
                "closing connections still streaming a response body after the shutdown drain deadline"
            );
            Ok(())
        }
    }
}

/// Resolves on the shutdown signal after cancelling `shutdown`, so streamed bodies end at their
/// next read. Bodies a stalled client never reads are bounded by [`serve_until_drained`].
pub(crate) async fn graceful_shutdown(shutdown: CancellationToken) {
    shutdown_signal().await;
    shutdown.cancel();
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let ctrl_c = async {
        // Install can fail on unusual hosts (PID 1 with no controlling terminal);
        // treat that as "no Ctrl-C available" rather than crashing the server.
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %err, "ctrl-c handler install failed; relying on SIGTERM only");
            std::future::pending::<()>().await;
        }
    };
    let term = async {
        match signal(SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "SIGTERM handler install failed; relying on Ctrl-C only");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    // Non-unix hosts (tests, dev on Windows): only Ctrl-C is wired.
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %err, "ctrl-c handler install failed");
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Long enough for a handler that outlives the drain deadline several times over.
    const HANDLER_RUNTIME: Duration = Duration::from_secs(600);

    #[test]
    fn secrets_cache_reuses_the_store_until_a_secret_is_written() {
        let home = tempfile::tempdir().expect("home");
        let mut writer = SecretStore::open_or_create(home.path()).expect("create store");
        writer.set("FIRST", "one").expect("set first");
        let secrets = SecretsCache::new(home.path());

        let first = secrets.open().expect("first open");
        let second = secrets.open().expect("second open");
        assert!(
            Arc::ptr_eq(&first, &second),
            "an unchanged store must be served from the cache"
        );

        writer.set("SECOND", "two").expect("set second");
        let reloaded = secrets.open().expect("reload");
        assert_eq!(reloaded.get("SECOND").expect("second secret"), "two");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_body_is_dropped_after_the_drain_deadline() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let started = tokio::time::Instant::now();

        serve_until_drained(
            std::future::pending(),
            shutdown,
            Arc::new(AtomicU64::new(0)),
        )
        .await
        .expect("drained");
        assert!(started.elapsed() >= SHUTDOWN_BODY_DRAIN_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn the_drain_deadline_starts_only_after_every_handler_returns() {
        let shutdown = CancellationToken::new();
        let active_requests = Arc::new(AtomicU64::new(1));
        let drain = tokio::spawn(serve_until_drained(
            std::future::pending(),
            shutdown.clone(),
            active_requests.clone(),
        ));
        shutdown.cancel();

        tokio::time::sleep(HANDLER_RUNTIME).await;
        assert!(!drain.is_finished(), "a running handler must not be cut");
        active_requests.store(0, Ordering::Relaxed);
        let handler_returned = tokio::time::Instant::now();
        drain.await.expect("join").expect("drained");
        assert!(handler_returned.elapsed() >= SHUTDOWN_BODY_DRAIN_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_drains_on_its_own_returns_without_waiting() {
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let started = tokio::time::Instant::now();

        serve_until_drained(
            std::future::ready(Ok(())),
            shutdown,
            Arc::new(AtomicU64::new(0)),
        )
        .await
        .expect("served");
        assert!(started.elapsed() < SHUTDOWN_BODY_DRAIN_TIMEOUT);
    }

    #[test]
    fn adapter_metadata_can_be_populated_from_override_registry() {
        let mut config = crate::config::load_config_from_str(include_str!(
            "../../tests/fixtures/valid-opencode-stack.toml"
        ))
        .expect("fixture parses");
        let registry = crate::runtime::install::agent_registry::RegistryCatalog::from_toml(
            r#"
[[agents]]
id = "opencode"
name = "Private OpenCode Adapter"
kind = "adapter"
headless_compatible = true
support_doc = "docs/agents/private-opencode.md"

[agents.adapter]
id = "opencode-acp"
github = "example/opencode-acp"

[agents.adapter.install.npm]
package = "@private/opencode-acp"
creates = "opencode-acp"

[agents.harness]
id = "private-opencode"

[agents.harness.install.npm]
package = "@private/opencode"
creates = "private-opencode"
"#,
        )
        .expect("override registry parses");

        populate_agent_adapter_from_registry(&mut config, &registry);

        let adapter = config.agent.adapter.expect("adapter metadata populated");
        assert_eq!(adapter.id, "opencode-acp");
        assert_eq!(adapter.name, "Private OpenCode Adapter");
        assert_eq!(adapter.upstream_agent, "private-opencode");
        assert_eq!(
            adapter.source_url.as_deref(),
            Some("https://github.com/example/opencode-acp")
        );
    }

    #[test]
    fn adapter_metadata_is_populated_from_adapter_override() {
        let mut config = crate::config::load_config_from_str(include_str!(
            "../../tests/fixtures/valid-opencode-stack.toml"
        ))
        .expect("fixture parses");
        config.agent.id = "goose".to_owned();
        config.agent.command = "custom-acp".to_owned();
        config.agent.install = None;
        config.agent.adapter_override = Some(crate::config::AgentAdapterOverrideConfig {
            command: "custom-acp".to_owned(),
            args: Vec::new(),
            github: Some("example/custom-acp".to_owned()),
            install: crate::config::AgentAdapterOverrideInstall {
                shell: None,
                npm: Some(crate::config::AgentAdapterOverrideNpmInstall {
                    package: "custom-acp".to_owned(),
                    creates: "custom-acp".to_owned(),
                }),
                github: None,
            },
            update: Default::default(),
        });
        if let Some(primary) = config.array.primary_target_mut() {
            primary.agent = config.agent.clone();
        }
        let registry = crate::runtime::install::agent_registry::RegistryCatalog::load_embedded()
            .expect("registry loads");

        populate_agent_adapter_from_registry(&mut config, &registry);

        let adapter = config.agent.adapter.expect("adapter metadata populated");
        assert_eq!(adapter.id, "custom-acp");
        assert_eq!(adapter.upstream_agent, "goose");
        assert_eq!(
            adapter.source_url.as_deref(),
            Some("https://github.com/example/custom-acp")
        );
    }
}
