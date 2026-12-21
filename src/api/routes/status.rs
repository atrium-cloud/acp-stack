use std::sync::atomic::Ordering;

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use http::StatusCode;
use serde::Serialize;

use super::super::core::AppState;
use super::logs::default_logs_limit;
use crate::config::AgentAdapterConfig;
use crate::envelope::ApiSuccess;
use crate::error::StackError;
use crate::runtime::agent::provider_keys::ResolvedProviderSnapshot;
use crate::runtime::agent::supervisor::AgentStateLabel;
use crate::runtime::health::HealthReport;

use super::agent::open_agent_environment;

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct StatusResponse {
    schema_version: i64,
    latest_event: Option<String>,
    /// True while any dependency apply is running install snippets,
    /// whether a `POST /v1/deps/apply`, an `acps deps apply`, or a detached
    /// background apply spawned by `acps init --deps-apply-async`. Derived
    /// from the live `deps_apply_runs` row (pid-checked) plus the daemon's
    /// own apply lock. Poll `GET /v1/deps/apply/runs/latest` for run identity
    /// and progress. Advisory: a caller about to restart or reconfigure the
    /// runtime should wait for it to clear; the apply itself survives a
    /// daemon restart (install children run in their own sessions).
    deps_apply_in_flight: bool,
    server: ServerInfo,
}

// CONSTANTS

/// Capability names advertised in [`ServerInfo::features`]. Orchestrators
/// test membership to gate a capability. An absent or empty `features`
/// list means none of these capabilities are present.
pub const FEATURE_NETWORK_PROVIDER_WORKLOAD_ENV: &str = "network-provider-workload-env";
pub const FEATURE_AGENT_TEST_JSON: &str = "agent-test-json";
pub const FEATURE_SANDBOX_MASK_FILES: &str = "sandbox-mask-files";
pub const FEATURE_MANAGED_NODE_RUNTIME: &str = "managed-node-runtime";
pub const FEATURE_SANDBOX_WORKLOAD_USER: &str = "sandbox-workload-user";
pub const FEATURE_SANDBOX_CAPABILITY_DROP: &str = "sandbox-capability-drop";
pub const FEATURE_SANDBOX_WORKLOAD_TERMINATION: &str = "sandbox-workload-termination";
pub const FEATURE_WORKLOAD_IO_IDENTITY: &str = "workload-io-identity";
pub const FEATURE_HOST_EXEC_TRUSTED_INPUTS: &str = "host-exec-trusted-inputs";
pub const FEATURE_INSTALL_WORKLOAD_REACHABILITY: &str = "install-workload-reachability";
pub const FEATURE_SANDBOX_REQUIRE_NETWORK_PROVIDER: &str = "sandbox-require-network-provider";
pub const FEATURE_SANDBOX_OFF_IDENTITY: &str = "sandbox-off-identity";
pub const FEATURE_WORKLOAD_IO_FOLLOW_LINKS: &str = "workload-io-follow-links";
pub const FEATURE_SANDBOX_WORKLOAD_ENV: &str = "sandbox-workload-env";
pub const FEATURE_PROVIDER_HTTP_PROXY: &str = "provider-http-proxy";
pub const FEATURE_INIT_PROVIDER_CHECK: &str = "init-provider-check";
pub const FEATURE_MANAGED_SECRET_ENVIRONMENT: &str = "managed-secret-environment";
pub const FEATURE_MANAGED_PROVIDER_CREDENTIAL_SET: &str = "managed-provider-credential-set";
pub const FEATURE_AGENT_UPDATE_COMPONENTS: &str = "agent-update-components";
pub const FEATURE_AGENT_UPDATE_ARCHIVES: &str = "agent-update-archives";
pub const FEATURE_INIT_PROVIDER_CHECK_TESTFLIGHT: &str = "init-provider-check-testflight";

pub(crate) const SERVER_FEATURES: &[&str] = &[
    FEATURE_NETWORK_PROVIDER_WORKLOAD_ENV,
    FEATURE_AGENT_TEST_JSON,
    FEATURE_SANDBOX_MASK_FILES,
    FEATURE_MANAGED_NODE_RUNTIME,
    FEATURE_SANDBOX_WORKLOAD_USER,
    FEATURE_SANDBOX_CAPABILITY_DROP,
    FEATURE_SANDBOX_WORKLOAD_TERMINATION,
    FEATURE_WORKLOAD_IO_IDENTITY,
    FEATURE_HOST_EXEC_TRUSTED_INPUTS,
    FEATURE_INSTALL_WORKLOAD_REACHABILITY,
    FEATURE_SANDBOX_REQUIRE_NETWORK_PROVIDER,
    FEATURE_SANDBOX_OFF_IDENTITY,
    FEATURE_WORKLOAD_IO_FOLLOW_LINKS,
    FEATURE_SANDBOX_WORKLOAD_ENV,
    FEATURE_PROVIDER_HTTP_PROXY,
    FEATURE_INIT_PROVIDER_CHECK,
    FEATURE_MANAGED_SECRET_ENVIRONMENT,
    FEATURE_MANAGED_PROVIDER_CREDENTIAL_SET,
    FEATURE_AGENT_UPDATE_COMPONENTS,
    FEATURE_AGENT_UPDATE_ARCHIVES,
    FEATURE_INIT_PROVIDER_CHECK_TESTFLIGHT,
];

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct ServerInfo {
    /// Running release version: its git tag without the leading `v`.
    version: &'static str,
    /// Advertised capability names, currently `network-provider-workload-env`,
    /// `agent-test-json`, `sandbox-mask-files`,
    /// `managed-node-runtime`, `sandbox-workload-user`, `sandbox-capability-drop`,
    /// `sandbox-workload-termination`, `workload-io-identity`,
    /// `host-exec-trusted-inputs`, `install-workload-reachability`,
    /// `sandbox-require-network-provider`, `sandbox-off-identity`,
    /// `workload-io-follow-links`, `sandbox-workload-env`,
    /// `provider-http-proxy`, `init-provider-check`,
    /// `managed-secret-environment`, `managed-provider-credential-set`,
    /// `agent-update-components`, `agent-update-archives`, and
    /// `init-provider-check-testflight`.
    /// The list grows over time; an absent or empty list means none are present.
    features: &'static [&'static str],
}

impl ServerInfo {
    fn current() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION"),
            features: SERVER_FEATURES,
        }
    }
}

/// In-flight probe: the daemon's own apply lock (non-blocking `try_lock`, so
/// the status route answers while an apply runs) OR a live `deps_apply_runs`
/// row, which also observes applies the daemon did not start (CLI, detached
/// init child). A poll is one read; the stale-row reconcile write runs only
/// when a `running` row is abandoned. Store failures degrade to the lock-only
/// signal rather than erroring the status route.
async fn deps_apply_in_flight(state: &AppState) -> bool {
    if state.deps_apply_lock.try_lock().is_err() {
        return true;
    }
    let is_live = crate::runtime::dependencies::deps_apply::deps_run_liveness();
    let live_run = match state
        .state
        .read(|store| store.running_deps_apply_run())
        .await
    {
        Ok(Some(run)) if !run.is_abandoned(&is_live) => Ok(Some(run)),
        Ok(Some(_)) => {
            state
                .state
                .write(|store| {
                    let is_live = crate::runtime::dependencies::deps_apply::deps_run_liveness();
                    if let Err(error) = store.reconcile_stale_deps_apply_runs(&is_live) {
                        tracing::warn!(%error, "status: deps apply stale-row reconcile failed");
                    }
                    store.running_deps_apply_run()
                })
                .await
        }
        other => other,
    };
    match live_run {
        Ok(run) => run.is_some(),
        Err(error) => {
            tracing::warn!(%error, "status: failed to read deps apply runs; reporting lock state only");
            false
        }
    }
}

pub(crate) async fn status_handler(
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<StatusResponse>, StackError> {
    let (schema_version, latest_event) = state
        .state
        .read(|store| Ok((store.schema_version()?, store.latest_event_timestamp()?)))
        .await?;
    Ok(ApiSuccess::new(StatusResponse {
        schema_version,
        latest_event,
        deps_apply_in_flight: deps_apply_in_flight(&state).await,
        server: ServerInfo::current(),
    }))
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct StatusAgentResponse {
    configured: bool,
    agent: AgentStatusJson,
    #[schemars(with = "crate::runtime::agent::supervisor::AgentStateLabel")]
    process_state: String,
    pid: Option<u32>,
    latest_failure: Option<AgentFailureJson>,
    lifecycle_events: Vec<AgentLifecycleJson>,
    configured_providers: Vec<ProviderStatusJson>,
    loaded_providers: Option<Vec<ProviderStatusJson>>,
    provider_restart_required: bool,
    /// Populated when configured-provider resolution fails (missing/unselected
    /// credential, corrupt secret). Carries a remote-safe message so the
    /// monitoring endpoint stays reachable in exactly the broken state an
    /// operator queries it to diagnose. `None` on the happy path.
    provider_error: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct ProviderStatusJson {
    /// Provider id, same namespace as `ProviderJson.id`.
    provider_id: String,
    alias: Option<String>,
    env_names: Vec<String>,
}

impl From<&ResolvedProviderSnapshot> for ProviderStatusJson {
    fn from(provider: &ResolvedProviderSnapshot) -> Self {
        Self {
            provider_id: provider.provider_id.clone(),
            alias: provider.alias.clone(),
            env_names: provider.env_names.clone(),
        }
    }
}

pub(crate) fn provider_snapshot_requires_restart(
    state: AgentStateLabel,
    loaded: Option<&[ResolvedProviderSnapshot]>,
    configured: &[ResolvedProviderSnapshot],
) -> bool {
    state == AgentStateLabel::Running && loaded != Some(configured)
}

/// Map a provider-resolution result into the status view. On failure the
/// monitoring endpoint degrades instead of erroring: `configured_providers`
/// is emptied and a remote-safe `provider_error` is surfaced so operators can
/// still read live state (and, for the array route, other targets) while a
/// credential is broken.
pub(crate) fn configured_providers_or_error(
    environment: std::result::Result<
        crate::runtime::agent::provider_keys::ResolvedAgentEnvironment,
        StackError,
    >,
) -> (Vec<ResolvedProviderSnapshot>, Option<String>) {
    match environment {
        Ok(environment) => (environment.providers, None),
        Err(error) => (Vec::new(), Some(error.public_message())),
    }
}

/// Restart-required signal for the status view. When resolution failed
/// (`resolution_failed`) the configured set is unknown, so a running agent
/// would otherwise read as "restart required" against its still-loaded
/// snapshot. Report false instead, since the signal is unknowable until the
/// credential is fixed.
pub(crate) fn provider_restart_required_for_status(
    resolution_failed: bool,
    state: AgentStateLabel,
    loaded: Option<&[ResolvedProviderSnapshot]>,
    configured: &[ResolvedProviderSnapshot],
) -> bool {
    !resolution_failed && provider_snapshot_requires_restart(state, loaded, configured)
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AgentStatusJson {
    id: String,
    name: String,
    command: String,
    args: Vec<String>,
    cwd: Option<String>,
    #[schemars(extend("enum" = ["never", "on-crash"]))]
    restart: String,
    adapter: Option<AgentAdapterConfig>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AgentLifecycleJson {
    id: String,
    created_at: String,
    event_kind: String,
    message: String,
    payload_json: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AgentFailureJson {
    id: String,
    created_at: String,
    event_kind: String,
    message: String,
    reason: String,
}

pub(crate) async fn status_agent_handler(
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<StatusAgentResponse>, StackError> {
    let config = state.refresh_array_runtime_from_disk().await?;
    let target_id = config.array.primary_target.clone();
    let target = state.agent_target(&target_id)?;
    let snapshot = target.supervisor.snapshot().await;
    let mut target_config = config.clone();
    target_config.agent = config
        .array
        .target(&target_id)
        .ok_or_else(|| StackError::InvalidParam {
            field: "target",
            reason: format!("unknown Array target `{target_id}`"),
        })?
        .agent
        .clone();
    let (configured_provider_snapshot, provider_error) =
        configured_providers_or_error(open_agent_environment(&state, &target_config));
    let provider_restart_required = provider_restart_required_for_status(
        provider_error.is_some(),
        snapshot.state,
        snapshot.loaded_providers.as_deref(),
        &configured_provider_snapshot,
    );
    let agent = target.live_agent_config.lock().await.clone();
    let agent_id = agent.id.clone();
    let (lifecycle_events, latest_failure) = state
        .state
        .read(move |store| {
            let lifecycle_events = store.query_agent_lifecycle(default_logs_limit())?;
            let latest_failure = store.latest_agent_failure(&agent_id)?;
            Ok((lifecycle_events, latest_failure))
        })
        .await?;
    Ok(ApiSuccess::new(StatusAgentResponse {
        configured: true,
        agent: AgentStatusJson {
            id: agent.id.clone(),
            name: agent.name.clone(),
            command: agent.command.clone(),
            args: agent.args.clone(),
            cwd: agent.cwd.clone(),
            restart: agent.restart.clone(),
            adapter: agent.adapter.clone(),
        },
        process_state: snapshot.state.as_wire_str().to_owned(),
        pid: snapshot.pid,
        latest_failure: latest_failure.map(|failure| AgentFailureJson {
            id: failure.id,
            created_at: failure.created_at,
            event_kind: failure.event_kind,
            message: failure.message,
            reason: failure.reason,
        }),
        lifecycle_events: lifecycle_events
            .into_iter()
            .map(|event| AgentLifecycleJson {
                id: event.id,
                created_at: event.created_at,
                event_kind: event.event_kind,
                message: event.message,
                payload_json: event.payload_json,
            })
            .collect(),
        configured_providers: configured_provider_snapshot
            .iter()
            .map(ProviderStatusJson::from)
            .collect(),
        loaded_providers: snapshot
            .loaded_providers
            .as_ref()
            .map(|providers| providers.iter().map(ProviderStatusJson::from).collect()),
        provider_restart_required,
        provider_error,
    }))
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct StatusConnectionsResponse {
    active_requests: u64,
}

pub(crate) async fn status_connections_handler(
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<StatusConnectionsResponse>, StackError> {
    Ok(ApiSuccess::new(StatusConnectionsResponse {
        active_requests: state.active_requests.load(Ordering::Relaxed),
    }))
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct HealthLiveResponse {
    ok: bool,
    server: ServerInfo,
}

/// `GET /v1/health/live`: session-authenticated liveness. Once the daemon is
/// accepting authenticated requests, this answers "is the process alive and the
/// router up?" without touching SQLite, the supervisor, or the workspace.
/// Readers that want subsystem detail should call `/v1/health/ready`.
pub(crate) async fn health_live_handler() -> ApiSuccess<HealthLiveResponse> {
    ApiSuccess::new(HealthLiveResponse {
        ok: true,
        server: ServerInfo::current(),
    })
}

/// `GET /v1/health/ready`: collects a fresh `HealthReport` and returns 200
/// when every subsystem is ok, otherwise 503 with the same body shape so
/// callers can pull the `failing` list and per-subsystem detail from a single
/// schema regardless of status code.
///
/// The envelope's top-level `ok` mirrors `report.ok` (not always `true`) so
/// the 503 case follows the envelope convention from `docs/specs/api/api.md`
/// where successful responses use `ok: true` and failure responses use
/// `ok: false`. Clients that key off envelope.ok see the same yes/no signal
/// as the HTTP status code.
pub(crate) async fn health_ready_handler(State(state): State<AppState>) -> Response {
    let report = HealthReport::collect(&state).await;
    let status = if report.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = serde_json::json!({
        "ok": report.ok,
        "data": report,
    });
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(alias: Option<&str>, revision: &str) -> ResolvedProviderSnapshot {
        ResolvedProviderSnapshot {
            provider_id: "opencode-go".to_owned(),
            alias: alias.map(str::to_owned),
            revision: Some(revision.to_owned()),
            env_names: vec!["OPENCODE_API_KEY".to_owned()],
        }
    }

    /// Feature names are a wire contract with orchestrators that gate calls and
    /// config writes on them; a rename is a breaking change, not a refactor.
    #[test]
    fn advertised_feature_names_are_stable() {
        let serialized = serde_json::to_value(ServerInfo::current()).expect("serialize");
        assert_eq!(
            serialized["features"],
            serde_json::json!([
                "network-provider-workload-env",
                "agent-test-json",
                "sandbox-mask-files",
                "managed-node-runtime",
                "sandbox-workload-user",
                "sandbox-capability-drop",
                "sandbox-workload-termination",
                "workload-io-identity",
                "host-exec-trusted-inputs",
                "install-workload-reachability",
                "sandbox-require-network-provider",
                "sandbox-off-identity",
                "workload-io-follow-links",
                "sandbox-workload-env",
                "provider-http-proxy",
                "init-provider-check",
                "managed-secret-environment",
                "managed-provider-credential-set",
                "agent-update-components",
                "agent-update-archives",
                "init-provider-check-testflight",
            ])
        );
    }

    #[test]
    fn provider_restart_only_applies_to_changed_running_snapshots() {
        let loaded = vec![provider(Some("go_1"), "revision-1")];
        assert!(!provider_snapshot_requires_restart(
            AgentStateLabel::Stopped,
            None,
            &loaded,
        ));
        assert!(!provider_snapshot_requires_restart(
            AgentStateLabel::Running,
            Some(&loaded),
            &loaded,
        ));
        assert!(provider_snapshot_requires_restart(
            AgentStateLabel::Running,
            Some(&loaded),
            &[provider(Some("go_2"), "revision-2")],
        ));
        assert!(provider_snapshot_requires_restart(
            AgentStateLabel::Running,
            Some(&loaded),
            &[provider(Some("go_1"), "revision-2")],
        ));
        assert!(provider_snapshot_requires_restart(
            AgentStateLabel::Running,
            None,
            &loaded,
        ));
    }

    #[test]
    fn provider_status_json_excludes_internal_revision() {
        let serialized = serde_json::to_value(ProviderStatusJson::from(&provider(
            Some("go_2"),
            "private-revision",
        )))
        .expect("serialize");

        assert_eq!(serialized["provider_id"], "opencode-go");
        assert_eq!(serialized["alias"], "go_2");
        assert!(serialized.get("revision").is_none());
        assert!(!serialized.to_string().contains("private-revision"));
    }

    #[test]
    fn configured_providers_pass_through_on_success() {
        let environment = crate::runtime::agent::provider_keys::ResolvedAgentEnvironment {
            env: std::collections::HashMap::new(),
            providers: vec![provider(Some("go_1"), "revision-1")],
        };
        let (providers, error) = configured_providers_or_error(Ok(environment));
        assert_eq!(providers.len(), 1);
        assert!(error.is_none());
    }

    #[test]
    fn broken_credential_degrades_to_error_marker_without_erroring() {
        let (providers, error) = configured_providers_or_error(Err(StackError::InvalidParam {
            field: "agent.providers.selected_aliases",
            reason: "provider `openrouter` has backup aliases".to_owned(),
        }));
        assert!(providers.is_empty());
        assert!(error.is_some());
    }

    #[test]
    fn failed_resolution_never_reports_restart_required() {
        let loaded = vec![provider(Some("go_1"), "revision-1")];
        assert!(provider_snapshot_requires_restart(
            AgentStateLabel::Running,
            Some(&loaded),
            &[],
        ));
        assert!(!provider_restart_required_for_status(
            true,
            AgentStateLabel::Running,
            Some(&loaded),
            &[],
        ));
        assert!(provider_restart_required_for_status(
            false,
            AgentStateLabel::Running,
            Some(&loaded),
            &[],
        ));
    }
}
