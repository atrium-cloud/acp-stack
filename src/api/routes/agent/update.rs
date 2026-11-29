//! Manual agent update over HTTP: the admin-tier update trigger and the
//! session-tier version-visibility read.

use super::*;

use crate::api::routes::status::SERVER_FEATURES;
use crate::config::DEFAULT_AGENT_AUTO_UPDATE_FREQUENCY;
use crate::runtime::install::agent_updater::{
    AgentUpdateComponents, AgentUpdateOptions, AgentUpdateReport, AgentUpdateSkipCode,
    NON_REGISTRY_SKIP_REASON, run_managed_agent_update, selects_any_step,
};
use crate::runtime::install::agent_version_check::{
    AgentVersionStatus, LiveLatestVersionResolver, build_agent_check_report,
};

/// Marks lifecycle events emitted by the HTTP route apart from the
/// auto-update timer's; the `agent_lifecycle` table has no source column.
const UPDATE_TRIGGER_API: &str = "api";

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub(crate) struct AgentUpdateRequest {
    #[serde(default)]
    force: bool,
    /// Absent updates every component to latest; present updates only the named ones.
    components: Option<AgentUpdateComponents>,
}

pub(crate) async fn agent_update_handler(
    State(state): State<AppState>,
    body: Option<Json<AgentUpdateRequest>>,
) -> std::result::Result<ApiSuccess<AgentUpdateReport>, StackError> {
    let request = body.map(|Json(request)| request).unwrap_or_default();
    let target_id = state.default_target_id().await?;
    let (config, target) = load_fresh_config_for_target(&state, &target_id).await?;
    let agent_id = config.agent.id.clone();
    // Everything fallible happens before `try_begin_update`; a `?` between
    // begin and finish would leave the supervisor stuck in `Updating`.
    let home = state.runtime_paths.home.clone();
    let state_path = state.runtime_paths.state_path.clone();
    if let Some(targets) = &request.components {
        targets.validate()?;
    }
    // A selection with no step for this agent is a no-op that leaves it running.
    if let Some(targets) = &request.components
        && !selects_any_step(&home, &config.agent, targets)?
    {
        return Ok(ApiSuccess::new(AgentUpdateReport {
            agent_id,
            updated: false,
            skipped: false,
            reason: None,
            skip_code: None,
            steps: Vec::new(),
        }));
    }

    // A running agent is stopped for the update and started again after it,
    // but only under the restart route's safety rule: a turn or permission in
    // flight keeps the agent up and the update skips. Config and env resolve
    // BEFORE the stop so a malformed config or missing secret fails the
    // request with the agent still up, mirroring the restart route.
    let restart_after = target.supervisor.is_running().await;
    if restart_after {
        ensure_array_process_start_allowed(&config, &target_id)?;
        open_agent_environment(&state, &config)?;
        let _mutation = state.lock_agent_config_mutation().await?;
        let stopped = target
            .supervisor
            .stop_when_restart_safe(&target.target_id, &state.state, &state.event_hub)
            .await?;
        if stopped.is_err() {
            return Ok(busy_skip(&state, agent_id).await);
        }
        // A permission that landed between the blocker query and the teardown
        // would otherwise stay pending and block every later stop.
        cancel_pending_acp_permissions_for_target(&state, &target_id, "agent-updated").await;
    }

    if !target.supervisor.try_begin_update().await {
        return Ok(busy_skip(&state, agent_id).await);
    }
    // Must stay a detached task with no await between `try_begin_update` and
    // `spawn`: a client disconnect cancels only this handler future, so an
    // inline await would strand the supervisor in `Updating`.
    let update_task = tokio::spawn(run_update_and_release(
        state.clone(),
        target.supervisor.clone(),
        home,
        state_path,
        config,
        AgentUpdateOptions {
            force: request.force,
            agent_running: false,
            components: request.components,
        },
        restart_after,
        target_id,
    ));
    match update_task.await {
        Ok(result) => result.map(ApiSuccess::new),
        Err(err) => Err(StackError::AgentInitializeFailed {
            reason: format!("agent update task join failed: {err}"),
        }),
    }
}

/// The busy skip: the agent stayed up because a turn or permission blocked the
/// stop, or the supervisor was mid-transition (start, stop, another update).
async fn busy_skip(state: &AppState, agent_id: String) -> ApiSuccess<AgentUpdateReport> {
    let code = AgentUpdateSkipCode::AgentBusy;
    append_update_lifecycle(
        state,
        "agent.update.skipped",
        "agent update skipped",
        serde_json::json!({
            "agent_id": agent_id,
            "reason": code.reason(),
            "skip_code": code,
            "trigger": UPDATE_TRIGGER_API,
        }),
    )
    .await;
    ApiSuccess::new(AgentUpdateReport::skipped(agent_id, code))
}

/// The post-lock update sequence: started event, blocking update, lock
/// release, terminal event. Runs detached from the request handler so it
/// always completes even when the HTTP caller disconnects. When the update
/// stopped a running agent (`restart_after`), the agent is started again
/// inside this task so a disconnect cannot strand it stopped. A failure is
/// recorded in `agent.update.failed` here; the boundary logs it when the caller
/// is still waiting, and the event is the record when it is not.
// A detached task takes its context by value; bundling the args would only
// rename the same move.
#[allow(clippy::too_many_arguments)]
async fn run_update_and_release(
    state: AppState,
    supervisor: std::sync::Arc<crate::runtime::agent::supervisor::AgentSupervisor>,
    home: std::path::PathBuf,
    state_path: std::path::PathBuf,
    config: Config,
    options: AgentUpdateOptions,
    restart_after: bool,
    target_id: String,
) -> std::result::Result<AgentUpdateReport, StackError> {
    let agent_id = config.agent.id.clone();
    append_update_lifecycle(
        &state,
        "agent.update.started",
        "agent update started",
        serde_json::json!({ "agent_id": agent_id, "trigger": UPDATE_TRIGGER_API }),
    )
    .await;
    let result = tokio::task::spawn_blocking(move || {
        run_managed_agent_update(home, state_path, config, options)
    })
    .await;
    supervisor.finish_update().await;
    let outcome = match result {
        Ok(Ok(report)) => {
            let (event_kind, event_message) = if report.skipped {
                ("agent.update.skipped", "agent update skipped")
            } else if report.has_failed_steps() {
                ("agent.update.failed", "agent update failed")
            } else {
                ("agent.update.finished", "agent update finished")
            };
            let mut payload = serde_json::to_value(&report).unwrap_or_else(|error| {
                tracing::warn!(
                    error = %crate::error::report(&error),
                    agent_id = %report.agent_id,
                    "agent update: report serialization failed; recording the agent id only",
                );
                serde_json::json!({ "agent_id": report.agent_id })
            });
            if let Some(object) = payload.as_object_mut() {
                object.insert(
                    "trigger".to_owned(),
                    serde_json::Value::String(UPDATE_TRIGGER_API.to_owned()),
                );
            }
            append_update_lifecycle(&state, event_kind, event_message, payload).await;
            Ok(report)
        }
        Ok(Err(err)) => {
            append_update_lifecycle(
                &state,
                "agent.update.failed",
                "agent update failed",
                serde_json::json!({ "error": crate::error::persisted_report(&err), "trigger": UPDATE_TRIGGER_API }),
            )
            .await;
            Err(err)
        }
        Err(err) => {
            // Pair the earlier `agent.update.started` row with a terminal
            // failure so the SQLite trail is never left open-ended.
            append_update_lifecycle(
                &state,
                "agent.update.failed",
                "agent update failed",
                serde_json::json!({ "error": crate::error::persisted_report(&err), "trigger": UPDATE_TRIGGER_API }),
            )
            .await;
            Err(StackError::AgentInitializeFailed {
                reason: format!("agent update task join failed: {err}"),
            })
        }
    };
    if restart_after {
        restart_agent_after_update(&state, &target_id).await;
    }
    outcome
}

/// Start the agent again after an update that stopped it. A failure is logged
/// rather than propagated: the update has already settled, and the next
/// session request starts the agent through `ensure_agent_started`.
async fn restart_agent_after_update(state: &AppState, target_id: &str) {
    let _mutation = match state.lock_agent_config_mutation().await {
        Ok(mutation) => mutation,
        Err(error) => {
            tracing::warn!(error = %error, target_id, "agent update: post-update restart could not take the config lock");
            return;
        }
    };
    match start_agent_target_locked(state, target_id).await {
        Ok(_) => {}
        // A concurrent lazy start already brought the agent up.
        Err(StackError::AgentAlreadyRunning) => {
            tracing::debug!(
                target_id,
                "agent update: post-update restart joined an in-flight start"
            );
        }
        Err(error) => {
            tracing::warn!(error = %error, target_id, "agent update: post-update restart failed; the next session request starts the agent");
        }
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AgentUpdateStatusResponse {
    agent_id: String,
    managed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pinned: Option<String>,
    auto_update: AgentAutoUpdatePolicyJson,
    components: Vec<AgentUpdateStatusComponent>,
    /// The `server.features` list of `GET /v1/status`, carried here for callers
    /// that store this body and gate update requests on it.
    features: &'static [&'static str],
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AgentAutoUpdatePolicyJson {
    enabled: bool,
    frequency: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AgentUpdateStatusComponent {
    #[schemars(extend("enum" = ["install", "harness", "adapter"]))]
    step: String,
    #[serde(flatten)]
    result: AgentVersionStatus,
}

pub(crate) async fn agent_update_status_handler(
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<AgentUpdateStatusResponse>, StackError> {
    let config = Config::load_lenient_from_path(&state.runtime_paths.config_path)?;
    let registry = load_active_registry_for_home(&state.runtime_paths.home)?;
    let agent_id = config.agent.id.clone();
    let pinned = config.agent.harness_version.clone();
    // An absent `[agent.auto_update]` section means disabled, matching the
    // timer; a concrete frequency is still reported so callers can render one.
    let auto_update = match config.agent.auto_update.as_ref() {
        Some(auto_update) => AgentAutoUpdatePolicyJson {
            enabled: auto_update.enabled,
            frequency: auto_update.frequency.clone(),
        },
        None => AgentAutoUpdatePolicyJson {
            enabled: false,
            frequency: DEFAULT_AGENT_AUTO_UPDATE_FREQUENCY.to_owned(),
        },
    };
    let entry = match registry.lookup_required(&agent_id) {
        Ok(entry) => entry.clone(),
        Err(StackError::AgentRegistryMissing { .. }) => {
            return Ok(ApiSuccess::new(AgentUpdateStatusResponse {
                agent_id,
                managed: false,
                reason: Some(NON_REGISTRY_SKIP_REASON.to_owned()),
                pinned,
                auto_update,
                components: Vec::new(),
                features: SERVER_FEATURES,
            }));
        }
        Err(error) => return Err(error),
    };
    let installed_agent_id = agent_id.clone();
    let installed_rows = state
        .state
        .read(move |store| store.latest_successful_installer_runs_for_agent(&installed_agent_id))
        .await?;
    // Upstream lookups are blocking HTTP; a failure degrades that component to
    // `unknown` in the report rather than failing the route.
    let agent_config = config.agent.clone();
    let report = tokio::task::spawn_blocking(move || {
        build_agent_check_report(
            &entry,
            &agent_config,
            &installed_rows,
            &LiveLatestVersionResolver,
        )
    })
    .await
    .map_err(|err| StackError::AgentInitializeFailed {
        reason: format!("agent version check task join failed: {err}"),
    })?;
    Ok(ApiSuccess::new(AgentUpdateStatusResponse {
        agent_id,
        managed: true,
        reason: None,
        pinned,
        auto_update,
        components: report
            .into_iter()
            .map(|(step, result)| AgentUpdateStatusComponent { step, result })
            .collect(),
        features: SERVER_FEATURES,
    }))
}

/// Record an `agent.update.*` lifecycle event; the update itself already
/// happened, so a failed append is warn-logged rather than propagated.
async fn append_update_lifecycle(
    state: &AppState,
    kind: &str,
    message: &str,
    payload: serde_json::Value,
) {
    let payload = payload.to_string();
    let lifecycle_kind = kind.to_owned();
    let lifecycle_message = message.to_owned();
    let appended = state
        .state
        .write(move |store| {
            store.append_agent_lifecycle(&lifecycle_kind, &lifecycle_message, &payload)?;
            Ok(())
        })
        .await;
    if let Err(err) = appended {
        tracing::warn!(error = %err, kind, "agent update: failed to record lifecycle event");
    }
}
