//! Bridge spawn and exit monitoring for the agent supervisor: the pre-spawn
//! integrity guard, the lifecycle rows, and the `on-crash` restart path.

use super::*;
use crate::redaction::redact_text;
use crate::runtime::agent::config_io::WorkloadHome;
use crate::runtime::agent::native_sessions;
use crate::runtime::mediation::commands::process::exit_signal;
use crate::runtime::sandbox::SandboxProfile;

#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_agent_bridge(
    home: &Path,
    target_id: &str,
    agent: &AgentConfig,
    workspace_root: &str,
    env: HashMap<String, String>,
    state: &StateHandle,
    session_changes: &SessionChangesHandle,
    event_hub: EventHub,
    permissions: Option<crate::runtime::mediation::permissions::PermissionService>,
    sandbox: crate::config::SandboxConfig,
    shell: String,
    network_provider: Option<crate::extensions::NetworkProviderExtension>,
) -> Result<(AgentCapabilitiesDto, AcpBridge)> {
    let cwd = resolve_agent_cwd(agent, workspace_root);

    // The integrity guard MUST run before spawning: `[agent].command` can
    // resolve to a different binary than the one the installer hashed.
    if let Some(expected) = agent.expected_sha256.as_deref() {
        verify_agent_binary_sha256(&agent.command, expected, home)?;
    }

    append_and_publish_agent_lifecycle(
        state,
        &event_hub,
        "agent.starting",
        "starting acp agent",
        json!({
            "target_id": target_id,
            "agent_id": agent.id,
            "command": agent.command,
            "adapter": agent.adapter,
        }),
    )
    .await?;

    let sink: Arc<dyn SessionEventSink> = Arc::new(StateStoreSessionSink::with_session_changes(
        target_id.to_owned(),
        state.clone(),
        session_changes.clone(),
    ));
    // Resolved per spawn so an on-crash restart sees the same identity checks as a cold start.
    let spawned = match crate::runtime::sandbox::SandboxProfile::resolve(&sandbox) {
        Ok(profile) => {
            AcpBridge::spawn(
                home,
                agent,
                env,
                cwd,
                sink,
                permissions.into(),
                &profile,
                &shell,
                network_provider.as_ref(),
                Some(crate::runtime::agent::acp_bridge::TerminalCommandLog {
                    state: state.clone(),
                    event_hub: event_hub.clone(),
                }),
                Some(target_id),
            )
            .await
        }
        Err(error) => Err(error),
    };
    let bridge = match spawned {
        Ok(bridge) => bridge,
        Err(err) => {
            let data = json!({
                "target_id": target_id,
                "agent_id": agent.id,
                "reason": redact_text(&err.to_string()),
            });
            if let Err(persist_err) = append_and_publish_agent_lifecycle(
                state,
                &event_hub,
                "agent.spawn_failed",
                "agent spawn failed",
                data,
            )
            .await
            {
                tracing::warn!(error = %persist_err, "failed to record agent.spawn_failed lifecycle row");
            }
            return Err(err);
        }
    };

    let capabilities = bridge.capabilities().clone();
    let pid = bridge.pid();

    let started_data = json!({
        "target_id": target_id,
        "agent_id": agent.id,
        "pid": pid,
        "adapter": agent.adapter,
    });
    let installed_components =
        match crate::runtime::install::agent_registry::RegistryCatalog::load_with_override(
            &crate::runtime::install::operator_registry_override(home),
        ) {
            Ok(registry) => {
                crate::runtime::install::agent_version_check::installed_components(&registry, agent)
            }
            Err(error) => {
                tracing::warn!(agent = %agent.id, %error, "registry unavailable; resolving installed components from agent config");
                crate::runtime::install::agent_version_check::InstalledComponents::from_agent_config(
                    agent,
                )
            }
        };
    let native_session_files = SandboxProfile::resolve(&sandbox).is_ok_and(|profile| {
        let workload = WorkloadHome::for_profile(&profile, home);
        native_sessions::has_session_store(&agent.id, &agent.env, &workload)
    });
    let agent_id = agent.id.clone();
    let started_payload = started_data.to_string();
    let started_row_result = state
        .write(move |store| {
            let mut capabilities = capabilities;
            capabilities.native_session_files = native_session_files;
            // Versions are read in the same job as the capability write so the stored
            // snapshot pairs this process's advertisement with the install it launched from.
            let installer_runs = store.latest_successful_installer_runs_for_agent(&agent_id)?;
            capabilities.attach_installed_versions(
                &agent_id,
                &installed_components,
                &installer_runs,
            );
            store.upsert_agent_capabilities(&agent_id, &capabilities.to_json()?)?;
            let row = store.append_agent_lifecycle(
                "agent.started",
                "agent initialized",
                &started_payload,
            )?;
            Ok((capabilities, row))
        })
        .await;
    let capabilities = match started_row_result {
        Ok((capabilities, row)) => {
            event_hub.publish_agent_event(&row.id, &row.created_at, "agent.started", started_data);
            capabilities
        }
        Err(err) => {
            if let Err(shutdown_err) = bridge.shutdown().await {
                tracing::warn!(
                    error = %shutdown_err,
                    "agent bridge shutdown after persist failure also failed"
                );
            }
            return Err(err);
        }
    };

    Ok((capabilities, bridge))
}

pub(super) fn spawn_bridge_exit_monitor(
    shared: SupervisorShared,
    bridge: Arc<AcpBridge>,
    restart_context: RestartContext,
) {
    tokio::spawn(async move {
        if let Err(err) = monitor_bridge_exit(shared, bridge, restart_context).await {
            tracing::warn!(error = %err, "agent supervisor: bridge exit monitor failed");
        }
    });
}

async fn monitor_bridge_exit(
    shared: SupervisorShared,
    bridge: Arc<AcpBridge>,
    restart_context: RestartContext,
) -> Result<()> {
    let Some(exit) = wait_for_bridge_exit(&bridge).await else {
        return Ok(());
    };
    if exit.planned {
        return Ok(());
    }

    let was_current_running_bridge = {
        let mut guard = shared.state.lock().await;
        match &*guard {
            AgentState::Running(current) if Arc::ptr_eq(current, &bridge) => {
                *guard = AgentState::Stopped;
                true
            }
            _ => false,
        }
    };
    if !was_current_running_bridge {
        return Ok(());
    }
    *shared.last_pid.write().await = None;
    *shared.loaded_providers.write().await = None;

    let reaped = match bridge.shutdown().await {
        Ok(status) => status,
        Err(err) => {
            tracing::warn!(error = %crate::error::report(&err), "agent supervisor: failed to reap crashed agent bridge");
            None
        }
    };
    // Even when `on-crash` respawns below, the fresh adapter process has no
    // sessions loaded, so `available` is the truthful status until re-attach.
    demote_sessions_on_agent_teardown(
        &restart_context.state_store,
        &restart_context.target_id,
        "agent_exited",
    )
    .await;

    let restart_policy = restart_context.agent.restart.as_str();
    let latest_exit = bridge.subscribe_exit().borrow().clone();
    append_and_publish_agent_lifecycle(
        &restart_context.state_store,
        &restart_context.event_hub,
        "agent.exited",
        "agent exited unexpectedly",
        bridge_exit_payload(
            &restart_context.target_id,
            &restart_context.agent.id,
            restart_policy,
            &exit,
            latest_exit.as_ref(),
            reaped.as_ref(),
            &bridge.stderr_tail(),
        ),
    )
    .await?;

    if restart_policy != "on-crash" {
        append_and_publish_agent_lifecycle(
            &restart_context.state_store,
            &restart_context.event_hub,
            "agent.restart_skipped",
            "agent restart skipped",
            json!({
                "target_id": restart_context.target_id,
                "agent_id": restart_context.agent.id,
                "restart": restart_policy,
                "reason": "restart policy is not on-crash",
            }),
        )
        .await?;
        return Ok(());
    }

    let backoff_ms = u64::try_from(AGENT_CRASH_RESTART_BACKOFF.as_millis()).unwrap_or(u64::MAX);
    append_and_publish_agent_lifecycle(
        &restart_context.state_store,
        &restart_context.event_hub,
        "agent.restart_scheduled",
        "agent restart scheduled",
        json!({
            "target_id": restart_context.target_id,
            "agent_id": restart_context.agent.id,
            "restart": restart_policy,
            "backoff_ms": backoff_ms,
        }),
    )
    .await?;
    tokio::time::sleep(AGENT_CRASH_RESTART_BACKOFF).await;

    {
        let mut guard = shared.state.lock().await;
        match &*guard {
            AgentState::Stopped => {
                *guard = AgentState::Starting;
            }
            AgentState::Starting
            | AgentState::Running(_)
            | AgentState::Stopping
            | AgentState::Updating => {
                tracing::debug!(
                    agent_id = %restart_context.agent.id,
                    "agent supervisor: automatic restart abandoned because state changed"
                );
                return Ok(());
            }
        }
    }

    // A recorded env launches with the config it resolved from, and native config is rewritten
    // from the verdicts the spawn's hide list reads, as at a start.
    let (config, env, providers) = match shared.respawn_launch.read().await.clone() {
        Some(recorded) => (
            recorded.config,
            recorded.environment.env,
            recorded.environment.providers,
        ),
        None => (
            restart_context.config.clone(),
            restart_context.env.clone(),
            restart_context.providers.clone(),
        ),
    };
    provision_for_launch(&config, &restart_context.home);
    match spawn_agent_bridge(
        &restart_context.home,
        &restart_context.target_id,
        &config.agent,
        &restart_context.workspace_root,
        env,
        &restart_context.state_store,
        &restart_context.session_changes,
        restart_context.event_hub.clone(),
        restart_context.permissions.clone(),
        restart_context.sandbox.clone(),
        restart_context.shell.clone(),
        restart_context.network_provider.clone(),
    )
    .await
    {
        Ok((capabilities, new_bridge)) => {
            let pid = new_bridge.pid();
            let new_bridge = Arc::new(new_bridge);
            {
                let mut guard = shared.state.lock().await;
                *guard = AgentState::Running(Arc::clone(&new_bridge));
            }
            *shared.capabilities.write().await = Some(capabilities);
            *shared.last_pid.write().await = pid;
            *shared.loaded_providers.write().await = Some(providers);
            spawn_list_sync_loop(shared.clone(), &new_bridge, &restart_context);
            spawn_bridge_exit_monitor(shared, new_bridge, restart_context);
        }
        Err(err) => {
            {
                let mut guard = shared.state.lock().await;
                *guard = AgentState::Stopped;
            }
            *shared.last_pid.write().await = None;
            *shared.loaded_providers.write().await = None;
            append_and_publish_agent_lifecycle(
                &restart_context.state_store,
                &restart_context.event_hub,
                "agent.restart_failed",
                "agent restart failed",
                json!({
                    "target_id": restart_context.target_id,
                    "agent_id": restart_context.agent.id,
                    "reason": redact_text(&err.to_string()),
                }),
            )
            .await?;
        }
    }

    Ok(())
}

async fn wait_for_bridge_exit(bridge: &AcpBridge) -> Option<AcpBridgeExit> {
    let exit_rx = bridge.subscribe_exit();
    loop {
        if let Some(exit) = exit_rx.borrow().clone() {
            return Some(exit);
        }
        match bridge.try_wait_child().await {
            Ok(Some(status)) => {
                return Some(AcpBridgeExit {
                    pid: bridge.pid(),
                    planned: bridge.planned_shutdown(),
                    reason: AcpBridgeExitReason::ProcessExited,
                    message: None,
                    exit_status: status.code(),
                    signal: exit_signal(&status),
                });
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = %err, "agent supervisor: child exit poll failed");
            }
        }
        tokio::time::sleep(AGENT_EXIT_POLL_INTERVAL).await;
    }
}

fn bridge_exit_payload(
    target_id: &str,
    agent_id: &str,
    restart_policy: &str,
    exit: &AcpBridgeExit,
    latest_exit: Option<&AcpBridgeExit>,
    reaped: Option<&std::process::ExitStatus>,
    stderr_tail: &str,
) -> Value {
    // A connection that ends first reports neither a code nor a signal. The exit watcher's later
    // report, or else the status `shutdown` reaped, then says how the process ended.
    let (exit_status, signal) = [Some(exit), latest_exit]
        .into_iter()
        .flatten()
        .find(|candidate| candidate.exit_status.is_some() || candidate.signal.is_some())
        .map(|candidate| (candidate.exit_status, candidate.signal.clone()))
        .unwrap_or_else(|| {
            (
                reaped.and_then(std::process::ExitStatus::code),
                reaped.and_then(exit_signal),
            )
        });
    json!({
        "target_id": target_id,
        "agent_id": agent_id,
        "pid": exit.pid,
        "planned": exit.planned,
        "reason": exit.reason.as_str(),
        "message": exit.message,
        "exit_status": exit_status,
        "signal": signal,
        "restart": restart_policy,
        "stderr_tail": (!stderr_tail.is_empty()).then_some(stderr_tail),
    })
}

pub(super) async fn append_and_publish_agent_lifecycle(
    state: &StateHandle,
    event_hub: &EventHub,
    event_kind: &str,
    message: &str,
    data: Value,
) -> Result<()> {
    let payload = data.to_string();
    let state = state.clone();
    let event_hub = event_hub.clone();
    let event_kind = event_kind.to_owned();
    let message = message.to_owned();
    // Spawned so a caller dropped mid-write still publishes the row it committed.
    tokio::spawn(async move {
        let job_event_kind = event_kind.clone();
        let row = state
            .write(move |store| store.append_agent_lifecycle(&job_event_kind, &message, &payload))
            .await?;
        event_hub.publish_agent_event(&row.id, &row.created_at, &event_kind, data);
        Ok(())
    })
    .await
    .map_err(|error| StackError::StateAccessFailed {
        reason: format!("agent lifecycle write task failed: {error}"),
    })?
}
