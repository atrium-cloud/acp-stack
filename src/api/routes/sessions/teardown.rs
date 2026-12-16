use super::*;

/// Decision reasons recorded on permission requests settled by a session
/// teardown. The cancel path has its own, recorded by the supervisor that
/// settles those requests.
const SESSION_CLOSED_PERMISSION_REASON: &str = "session-closed";
const SESSION_DETACHED_PERMISSION_REASON: &str = "session-detached";
pub(super) const SESSION_DELETED_PERMISSION_REASON: &str = "session-deleted";

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionsCancelResponse {
    session_id: String,
}

pub(crate) async fn sessions_cancel_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsTargetParams>,
) -> std::result::Result<ApiSuccess<SessionsCancelResponse>, StackError> {
    let target = target_for_session_wind_down(&state, &id, params.target_id.as_deref()).await?;
    // The cancel itself settles this session's pending permission requests: an
    // agent parked on one cannot end its turn until it is answered, and the
    // supervisor waits for that turn to settle before returning.
    target
        .supervisor
        .cancel_session(&id, &state.state, &state.permissions)
        .await?;
    Ok(ApiSuccess::new(SessionsCancelResponse { session_id: id }))
}

pub(crate) async fn sessions_close_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsTargetParams>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let target = target_for_session_wind_down(&state, &id, params.target_id.as_deref()).await?;
    let (record, closed_subagents) = target.supervisor.close_session(&id, &state.state).await?;
    for session_id in std::iter::once(&id).chain(&closed_subagents) {
        cancel_pending_acp_permissions_for_session(
            &state,
            session_id,
            SESSION_CLOSED_PERMISSION_REASON,
        )
        .await;
    }
    let (blank, tasks) = session_row_details(&state, &id).await?;
    let response = SessionResponse::new(record, blank).with_background_tasks(tasks);
    Ok(ApiSuccess::new(response))
}

pub(crate) async fn sessions_detach_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsTargetParams>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let target = target_for_session_wind_down(&state, &id, params.target_id.as_deref()).await?;
    let (record, subagents) = target.supervisor.detach_session(&id, &state.state).await?;
    for session_id in std::iter::once(&id).chain(&subagents) {
        cancel_pending_acp_permissions_for_session(
            &state,
            session_id,
            SESSION_DETACHED_PERMISSION_REASON,
        )
        .await;
    }
    let (blank, tasks) = session_row_details(&state, &id).await?;
    let response = SessionResponse::new(record, blank).with_background_tasks(tasks);
    Ok(ApiSuccess::new(response))
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionsDeleteResponse {
    session_id: String,
    deleted: bool,
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsDeleteParams {
    #[serde(default, alias = "target")]
    target_id: Option<String>,
    /// Delete the session only while it is blank; otherwise answer `deleted: false`
    /// and leave it untouched.
    #[serde(default)]
    only_blank: bool,
}

pub(crate) async fn sessions_delete_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsDeleteParams>,
) -> std::result::Result<ApiSuccess<SessionsDeleteResponse>, StackError> {
    // Unknown ids are a silent success per ACP session/delete, so this uses a single lookup rather
    // than the shared resolvers, which would turn a concurrent delete racing this handler into a 404.
    let session_id = id.clone();
    let stored_target_id = state
        .state
        .read(move |store| {
            Ok(store
                .get_session(&session_id)?
                .map(|record| record.target_id))
        })
        .await?;
    let Some(stored_target_id) = stored_target_id else {
        return Ok(ApiSuccess::new(SessionsDeleteResponse {
            session_id: id,
            deleted: false,
        }));
    };
    if let Some(asserted) = params.target_id.as_deref()
        && asserted != stored_target_id
    {
        return Err(StackError::InvalidParam {
            field: "target",
            reason: format!(
                "session `{id}` belongs to target `{stored_target_id}`, not `{asserted}`"
            ),
        });
    }
    let target = state.existing_session_target(&stored_target_id).await?;
    // The supervisor settles the session's pending permissions before the local wipe.
    let supervisor = &target.supervisor;
    let deleted = if params.only_blank {
        supervisor
            .delete_blank_session(
                &id,
                &state.state,
                &state.permissions,
                SESSION_DELETED_PERMISSION_REASON,
            )
            .await?
    } else {
        supervisor
            .delete_session(
                &id,
                &state.state,
                &state.permissions,
                SESSION_DELETED_PERMISSION_REASON,
            )
            .await?
    }
    .is_some();
    Ok(ApiSuccess::new(SessionsDeleteResponse {
        session_id: id,
        deleted,
    }))
}

/// When a session closes, any in-flight ACP-source permission rows for that
/// session must be settled. Otherwise the operator UI shows stale "pending"
/// rows that won't resolve until the per-request timer fires (default 5
/// minutes). The ACP-side prompt-turn is already dead; the durable row should
/// reflect that immediately. Cancel and delete settle theirs inside the
/// supervisor: cancel because the answer lets the agent end its turn, delete
/// because the decision events must land before the session log is wiped.
async fn cancel_pending_acp_permissions_for_session(
    state: &AppState,
    session_id: &str,
    reason: &str,
) {
    if let Err(err) = state
        .permissions
        .cancel_pending_for_session(session_id, reason)
        .await
    {
        tracing::warn!(
            error = %err,
            session_id,
            "failed to cancel pending ACP permissions on session teardown",
        );
    }
}
