//! `PUT /v1/agent/launch-env`: the launch-env overlay every agent adapter spawn takes.

use std::collections::BTreeMap;

use super::super::extensions::launch_env_request;
use super::super::status::provider_snapshot_requires_restart;
use super::*;
use crate::extensions::managed_state::{
    AGENT_ENVIRONMENT_LIVE, AGENT_ENVIRONMENT_RESTART_REQUIRED,
};
use crate::runtime::agent::launch_env_overlay::{
    validate_launch_env_overlay, write_launch_env_overlay,
};
use crate::runtime::agent::supervisor::AgentStateLabel;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct LaunchEnvOverlayBody {
    /// The whole overlay, replacing the stored one: variable names to values.
    env: BTreeMap<String, String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct LaunchEnvOverlayResponse {
    /// The stored overlay.
    env: BTreeMap<String, String>,
    /// `live` when the running adapter took the overlay through `_acpStack/launch_env` or no
    /// adapter runs, so the next spawn takes it; `restart_required` otherwise.
    #[schemars(extend("enum" = ["live", "restart_required"]))]
    agent_environment: &'static str,
}

pub(crate) async fn agent_launch_env_put_handler(
    State(state): State<AppState>,
    Json(body): Json<LaunchEnvOverlayBody>,
) -> std::result::Result<ApiSuccess<LaunchEnvOverlayResponse>, StackError> {
    // Serialized with the provider apply, whose push carries the overlay too.
    let _mutation = state.lock_agent_config_mutation().await?;
    let (config, target) = state.default_agent_target().await?;
    validate_launch_env_overlay(&config, &body.env)?;
    write_launch_env_overlay(&state.runtime_paths.home, &body.env)?;
    let agent_environment = push_overlay(&state, &target, &config).await;
    Ok(ApiSuccess::new(LaunchEnvOverlayResponse {
        env: body.env,
        agent_environment,
    }))
}

/// Hand the running adapter the overlay with the provider env it holds, as one whole push.
async fn push_overlay(
    state: &AppState,
    target: &AgentTargetRuntime,
    config: &Config,
) -> &'static str {
    let snapshot = target.supervisor.snapshot().await;
    match snapshot.state {
        // The next spawn, a pending crash respawn among them, reads the overlay from disk.
        AgentStateLabel::Stopped => return AGENT_ENVIRONMENT_LIVE,
        AgentStateLabel::Running => {}
        _ => return AGENT_ENVIRONMENT_RESTART_REQUIRED,
    }
    let takes_launch_env = snapshot
        .latest_capabilities
        .as_ref()
        .is_some_and(AgentCapabilitiesDto::supports_launch_env);
    if !takes_launch_env {
        return AGENT_ENVIRONMENT_RESTART_REQUIRED;
    }
    let home = &state.runtime_paths.home;
    let pushed = async {
        let environment = open_agent_environment(state, config)?;
        // Providers waiting on a restart stay that way: the restart takes the overlay from disk,
        // and a push now would report them loaded.
        let loaded = snapshot.loaded_providers.as_deref();
        if provider_snapshot_requires_restart(snapshot.state, loaded, &environment.providers) {
            return Ok(AGENT_ENVIRONMENT_RESTART_REQUIRED);
        }
        let managed_names = crate::secrets::managed_environment_for_home(home)?
            .into_keys()
            .collect();
        let request =
            launch_env_request(target, config, &environment, home, &managed_names).await?;
        let supervisor = &target.supervisor;
        supervisor
            .push_launch_env(environment, config.clone(), &request)
            .await?;
        Ok::<_, StackError>(AGENT_ENVIRONMENT_LIVE)
    };
    match pushed.await {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(
                error = %crate::error::report(&error),
                "launch env overlay push failed; the running Agent restarts to take it"
            );
            AGENT_ENVIRONMENT_RESTART_REQUIRED
        }
    }
}
