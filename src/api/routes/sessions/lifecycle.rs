use super::*;

/// Longest fork `instructions` accepted, in bytes after trimming.
const MAX_FORK_INSTRUCTIONS_BYTES: usize = 8 * 1024;

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsCreateBody {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, alias = "target")]
    target_id: Option<String>,
    // `mcp_servers` is deliberately absent: accepting an ad-hoc list from session-tier
    // callers would let any session-key holder request arbitrary agent-side execution.
}

pub(crate) async fn sessions_create_handler(
    State(state): State<AppState>,
    body: Option<Json<SessionsCreateBody>>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let Json(payload) = body.unwrap_or_default();
    let cwd = resolve_session_cwd(payload.cwd, &state.config.workspace.root)?;
    let mcp_servers = open_mcp_servers(&state, &state.config)?;
    let target = state
        .session_agent_target(payload.target_id.as_deref())
        .await?;
    ensure_agent_started(&state, &target.target_id).await?;
    // The live cache, not `state.config.agent`: without it a post-restart session would
    // receive the stale config and silently downgrade to the prior model.
    let agent_for_session = target.live_agent_config.lock().await.clone();
    let mut outcome = target
        .supervisor
        .create_session(
            &target.target_id,
            &agent_for_session,
            &state.config.workspace.root,
            Some(cwd),
            mcp_servers,
            &state.state,
        )
        .await?;
    persist_mcp_attached(&state, &mut outcome).await;
    // A session/new session has no prompt yet.
    Ok(ApiSuccess::new(SessionResponse::attached(outcome, true)))
}

pub(crate) async fn sessions_get_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsTargetParams>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let (record, subagent, blank, background_tasks) = state
        .state
        .read(move |store| {
            Ok((
                store.require_live_session(&id)?,
                store.get_subagent(&id)?,
                store.is_session_blank(&id)?,
                store.session_background_tasks(&id)?,
            ))
        })
        .await?;
    if let Some(asserted) = params.target_id.as_deref()
        && asserted != record.target_id
    {
        return Err(StackError::InvalidParam {
            field: "target",
            reason: format!(
                "session `{}` belongs to target `{}`, not `{asserted}`",
                record.id, record.target_id
            ),
        });
    }
    Ok(ApiSuccess::new(
        SessionResponse::new(record, blank)
            .with_subagent(subagent)
            .with_background_tasks(background_tasks),
    ))
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsLoadBody {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, alias = "target")]
    target_id: Option<String>,
    // See `SessionsCreateBody`: MCP servers come from admin config, not
    // session-tier request bodies, until a proper policy surface lands.
}

pub(crate) async fn sessions_load_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<SessionsLoadBody>>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let Json(payload) = body.unwrap_or_default();
    let target = target_for_existing_session(&state, &id, payload.target_id.as_deref()).await?;
    ensure_agent_started(&state, &target.target_id).await?;
    let cwd = payload
        .cwd
        .map(|raw| resolve_session_cwd(Some(raw), &state.config.workspace.root))
        .transpose()?;
    let mcp_servers = open_mcp_servers(&state, &state.config)?;
    let mut outcome = target
        .supervisor
        .load_session(
            &id,
            cwd,
            mcp_servers,
            &state.config.workspace.root,
            &state.state,
        )
        .await?;
    persist_mcp_attached(&state, &mut outcome).await;
    let (blank, tasks) = session_row_details(&state, &id).await?;
    let response = SessionResponse::attached(outcome, blank).with_background_tasks(tasks);
    Ok(ApiSuccess::new(response))
}

pub(crate) async fn sessions_resume_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<SessionsLoadBody>>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let Json(payload) = body.unwrap_or_default();
    let target = target_for_existing_session(&state, &id, payload.target_id.as_deref()).await?;
    ensure_agent_started(&state, &target.target_id).await?;
    let cwd = payload
        .cwd
        .map(|raw| resolve_session_cwd(Some(raw), &state.config.workspace.root))
        .transpose()?;
    let mcp_servers = open_mcp_servers(&state, &state.config)?;
    let mut outcome = target
        .supervisor
        .resume_session(
            &id,
            cwd,
            mcp_servers,
            &state.config.workspace.root,
            &state.state,
        )
        .await?;
    persist_mcp_attached(&state, &mut outcome).await;
    let (blank, tasks) = session_row_details(&state, &id).await?;
    let response = SessionResponse::attached(outcome, blank).with_background_tasks(tasks);
    Ok(ApiSuccess::new(response))
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsForkBody {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default, alias = "target")]
    target_id: Option<String>,
    /// Instructions for the forked session, handed to an adapter that advertises
    /// `_meta.acpStack.forkInstructions`, outside the child's prompts and events.
    #[serde(default)]
    instructions: Option<String>,
    /// Trim the context the forked session's agent receives, through an adapter that
    /// advertises `_meta.acpStack.forkTrim`. The child's prompts and events stay whole.
    #[serde(default)]
    trim: bool,
}

/// The trimmed fork instructions, refusing blank or oversized text.
fn validated_fork_instructions(raw: Option<String>) -> Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let instructions = raw.trim();
    if instructions.is_empty() {
        return Err(StackError::InvalidParam {
            field: "instructions",
            reason: "instructions must not be blank".to_owned(),
        });
    }
    if instructions.len() > MAX_FORK_INSTRUCTIONS_BYTES {
        return Err(StackError::InvalidParam {
            field: "instructions",
            reason: format!(
                "instructions are {} bytes, over the {MAX_FORK_INSTRUCTIONS_BYTES}-byte cap",
                instructions.len()
            ),
        });
    }
    Ok(Some(instructions.to_owned()))
}

pub(crate) async fn sessions_fork_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<SessionsForkBody>>,
) -> std::result::Result<ApiSuccess<SessionResponse>, StackError> {
    let Json(payload) = body.unwrap_or_default();
    let instructions = validated_fork_instructions(payload.instructions)?;
    let target = target_for_existing_session(&state, &id, payload.target_id.as_deref()).await?;
    ensure_agent_started(&state, &target.target_id).await?;
    let cwd = payload
        .cwd
        .map(|raw| resolve_session_cwd(Some(raw), &state.config.workspace.root))
        .transpose()?;
    let mcp_servers = open_mcp_servers(&state, &state.config)?;
    let mut outcome = target
        .supervisor
        .fork_session(
            &id,
            cwd,
            mcp_servers,
            &state.config.workspace.root,
            payload.message_id,
            instructions,
            payload.trim,
            &state.state,
        )
        .await?;
    persist_mcp_attached(&state, &mut outcome).await;
    // A fork holds its parent's history.
    Ok(ApiSuccess::new(SessionResponse::attached(outcome, false)))
}

/// Record the attached MCP servers, then refresh the outcome's session row so
/// the response carries the change and event positions that append advanced.
async fn persist_mcp_attached(
    state: &AppState,
    outcome: &mut crate::runtime::agent::supervisor::SessionAttachOutcome,
) {
    if outcome.attached_mcp.is_empty() {
        return;
    }
    let session_id = outcome.record.id.clone();
    let payload = serde_json::json!({
        "session_id": session_id,
        "server_names": outcome.attached_mcp,
    });
    let payload_text = payload.to_string();
    let attached_session_id = session_id.clone();
    // The inner result is the read-back, so a failed re-read keeps the appended event.
    let appended = state
        .state
        .write(move |store| {
            store.append_session_event_with_source(
                &attached_session_id,
                "info",
                "mcp.session_attached",
                crate::state::EVENT_SOURCE_API,
                "mcp servers attached to session",
                &payload_text,
            )?;
            Ok(store.get_session(&attached_session_id))
        })
        .await;
    let reread = match appended {
        Ok(reread) => reread,
        Err(err) => {
            tracing::warn!(error = %err, session_id, "failed to record mcp.session_attached event");
            return;
        }
    };
    match reread {
        Ok(Some(record)) => outcome.record = record,
        Ok(None) => {
            tracing::warn!(
                session_id,
                "session row vanished after mcp.session_attached"
            );
        }
        Err(err) => tracing::warn!(
            error = %err,
            session_id,
            "failed to re-read the session after mcp.session_attached"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused_field(raw: &str) -> &'static str {
        match validated_fork_instructions(Some(raw.to_owned())) {
            Err(StackError::InvalidParam { field, .. }) => field,
            other => panic!("expected an invalid instructions param, got {other:?}"),
        }
    }

    #[test]
    fn fork_instructions_are_trimmed_and_optional() {
        assert_eq!(validated_fork_instructions(None).expect("absent"), None);
        assert_eq!(
            validated_fork_instructions(Some("\n  Keep to reading.  \n".to_owned()))
                .expect("present"),
            Some("Keep to reading.".to_owned())
        );
    }

    #[test]
    fn blank_fork_instructions_are_refused() {
        assert_eq!(refused_field(" \n\t "), "instructions");
    }

    #[test]
    fn fork_instructions_over_the_byte_cap_are_refused() {
        let at_cap = "é".repeat(MAX_FORK_INSTRUCTIONS_BYTES / 2);
        assert!(validated_fork_instructions(Some(at_cap.clone())).is_ok());
        assert_eq!(refused_field(&format!("{at_cap}x")), "instructions");
    }
}
