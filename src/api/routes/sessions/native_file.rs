use std::path::PathBuf;

use super::teardown::SESSION_DELETED_PERMISSION_REASON;
use super::*;
use crate::api::routes::native_config::native_workload_home;
use crate::runtime::agent::acp_bridge::PartitionedMcpServers;
use crate::runtime::agent::config_io::WorkloadHome;
use crate::runtime::agent::native_sessions::{
    NativeSessionFile, ValidatedSessionFile, find_session_file, native_session_error,
    read_session_file, remove_session_file, session_store, validate_session_file,
    write_session_file,
};
use crate::runtime::sandbox::SandboxProfile;
use crate::workload_fs::{self, DEFAULT_JOB_TIMEOUT};

pub(crate) async fn sessions_native_file_get_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> std::result::Result<ApiSuccess<NativeSessionFile>, StackError> {
    let record = state
        .state
        .read(move |store| store.require_live_session(&id))
        .await?;
    let target = state.existing_session_target(&record.target_id).await?;
    let env = target.live_agent_config.lock().await.env.clone();
    let workload = native_workload_home(&state)?;
    let store = session_store(&record.agent_id, &env, &workload)?;
    let file = read_session_file(&workload, &store, &record.agent_session_id)?;
    Ok(ApiSuccess::new(file))
}

pub(crate) async fn sessions_native_file_import_handler(
    State(state): State<AppState>,
    Json(body): Json<NativeSessionFile>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let target = state.session_agent_target(None).await?;
    let agent = target.live_agent_config.lock().await.clone();
    let workload = native_workload_home(&state)?;
    let store = session_store(&agent.id, &agent.env, &workload)?;
    let root = std::path::Path::new(&state.config.workspace.root);
    let file = validate_session_file(&store, &body, root)?;
    let agent_session_id = &file.agent_session_id;
    if imported_row(&state, &target, agent_session_id)
        .await?
        .is_some()
        || find_session_file(&workload, &store, agent_session_id)?.is_some()
    {
        return Err(native_session_error("session.native_file_exists"));
    }
    ensure_agent_started(&state, &target.target_id).await?;
    ensure_session_cwd(&state, file.cwd_relative.clone()).await?;
    write_session_file(&workload, &file, body.content.into_bytes())?;
    match load_imported_session(&state, &target, agent_session_id).await {
        // The imported row is Agent-listed.
        Ok(record) => Ok(ApiSuccess::new(SessionResponse::new(record, false))),
        Err(error) => {
            discard_import(&state, &target, &workload, &file).await;
            Err(error)
        }
    }
}

async fn imported_row(
    state: &AppState,
    target: &AgentTargetRuntime,
    agent_session_id: &str,
) -> Result<Option<SessionRecord>> {
    let target_id = target.target_id.clone();
    let agent_session_id = agent_session_id.to_owned();
    state
        .state
        .read(move |store| {
            store.get_session_by_target_agent_session_id(&target_id, &agent_session_id)
        })
        .await
}

/// Create the header cwd below the workspace root as the workload identity, as the agent would.
async fn ensure_session_cwd(state: &AppState, relative: PathBuf) -> Result<()> {
    if relative.as_os_str().is_empty() {
        return Ok(());
    }
    let profile = SandboxProfile::resolve(&state.config.workspace.sandbox)?;
    let dir_mode = crate::workspace::workload_write_options(&profile).dir_mode;
    let root = PathBuf::from(&state.config.workspace.root);
    profile
        .executor()
        .run_async(DEFAULT_JOB_TIMEOUT, move || {
            let anchor = crate::workspace::open_root(&root, &relative.to_string_lossy())?;
            workload_fs::create_dir_all(&anchor, &relative, dir_mode)
        })
        .await
}

/// List the written file into a row and load it once, so its history lands as events, then
/// release the agent process the load opened.
async fn load_imported_session(
    state: &AppState,
    target: &AgentTargetRuntime,
    agent_session_id: &str,
) -> Result<SessionRecord> {
    let root = &state.config.workspace.root;
    let supervisor = &target.supervisor;
    supervisor
        .sync_listed_sessions(&target.target_id, root, &state.state)
        .await?;
    let row = imported_row(state, target, agent_session_id)
        .await?
        .ok_or_else(|| native_session_error("agent.native_session_not_listed"))?;
    let no_mcp = PartitionedMcpServers::default();
    supervisor
        .load_session(&row.id, None, no_mcp, root, &state.state)
        .await?;
    Ok(supervisor.detach_session(&row.id, &state.state).await?.0)
}

/// Undo a failed import: the supervisor's delete for a listed row, else the written file.
async fn discard_import(
    state: &AppState,
    target: &AgentTargetRuntime,
    workload: &WorkloadHome,
    file: &ValidatedSessionFile,
) {
    let discarded = match imported_row(state, target, &file.agent_session_id).await {
        Ok(Some(row)) => target
            .supervisor
            .delete_session(
                &row.id,
                &state.state,
                &state.permissions,
                SESSION_DELETED_PERMISSION_REASON,
            )
            .await
            .map(drop),
        Ok(None) => remove_session_file(workload, file),
        Err(error) => Err(error),
    };
    if let Err(error) = discarded {
        tracing::warn!(
            error = %crate::error::report(&error),
            agent_session_id = %file.agent_session_id,
            "failed to discard a failed native session import"
        );
    }
}
