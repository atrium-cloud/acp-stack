use super::*;

pub(crate) async fn handle_initialize(
    state: SharedState,
    request: InitializeRequest,
    responder: Responder<InitializeResponse>,
    _connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let mut state = state.lock().await;
    if state.args.initialize_error {
        return responder.respond_with_error(Error::new(-32000, "fake initialize failure"));
    }
    if state.args.require_client_info {
        let Some(client_info) = request.client_info.as_ref() else {
            return responder.respond_with_error(Error::new(-32000, "missing clientInfo"));
        };
        if client_info.name != "acp-stack" || client_info.version != env!("CARGO_PKG_VERSION") {
            return responder.respond_with_error(Error::new(-32000, "unexpected clientInfo"));
        }
    }
    state.client_capabilities = Some(request.client_capabilities.clone());
    let mut session_capabilities = SessionCapabilities::new();
    if !state.args.no_cap_list_session {
        session_capabilities = session_capabilities.list(SessionListCapabilities::new());
    }
    if !state.args.no_cap_resume_session {
        session_capabilities = session_capabilities.resume(SessionResumeCapabilities::new());
    }
    if !state.args.no_cap_close_session {
        session_capabilities = session_capabilities.close(SessionCloseCapabilities::new());
    }
    if !state.args.no_cap_delete_session {
        session_capabilities = session_capabilities.delete(SessionDeleteCapabilities::new());
    }
    if !state.args.no_cap_fork_session {
        session_capabilities = session_capabilities.fork(SessionForkCapabilities::new());
    }
    let mut capabilities = AgentCapabilities::new()
        .load_session(!state.args.no_cap_load_session)
        .prompt_capabilities(PromptCapabilities::new())
        .session_capabilities(session_capabilities);
    if state.args.cap_mcp_http {
        capabilities = capabilities.mcp_capabilities(McpCapabilities::new().http(true));
    }
    let mut acp_stack = serde_json::Map::new();
    if state.args.launch_env_record.is_some() {
        acp_stack.insert("launchEnv".to_owned(), serde_json::json!({}));
    }
    if state.args.cap_fork_trim {
        acp_stack.insert("forkTrim".to_owned(), serde_json::json!({}));
    }
    if state.args.cap_fork_through_cursor {
        acp_stack.insert("forkThroughCursor".to_owned(), serde_json::json!({}));
    }
    if !acp_stack.is_empty() {
        let mut meta = serde_json::Map::new();
        meta.insert("acpStack".to_owned(), serde_json::Value::Object(acp_stack));
        capabilities = capabilities.meta(meta);
    }
    responder.respond(
        InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(capabilities)
            .agent_info(
                Implementation::new("placebo-agent", env!("CARGO_PKG_VERSION"))
                    .title(state.title.clone()),
            ),
    )
}

pub(crate) async fn handle_new_session(
    state: SharedState,
    request: NewSessionRequest,
    responder: Responder<NewSessionResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let mut state = state.lock().await;
    if state.args.session_new_error {
        return responder.respond_with_error(Error::new(-32000, "fake session/new failure"));
    }
    if state.args.session_new_exit {
        std::process::exit(1);
    }
    if let Some(detail) = &state.args.session_new_error_detail {
        return responder.respond_with_error(
            Error::new(-32000, format!("fake session/new failure: {detail}"))
                .data(serde_json::json!({ "detail": detail })),
        );
    }
    if state.args.session_new_stall {
        drop(state);
        loop {
            tokio::time::sleep(STALL_SLEEP).await;
        }
    }
    let session_id = format!("{}{}", FIXTURE_SESSION_PREFIX, state.next_session);
    state.next_session += 1;
    state.created_sessions.push(CreatedSession {
        id: session_id.clone(),
        cwd: request.cwd,
    });
    state.opened_sessions.insert(session_id.clone());
    let mut response = NewSessionResponse::new(session_id.clone())
        .config_options(state.config_options(&session_id));
    if let Some(modes) = state.session_modes() {
        response = response.modes(modes);
    }
    responder.respond(response)?;
    if state.args.emit_update_after_answer {
        send_after_answer_update(&connection, &session_id, "session/new")?;
    }
    Ok(())
}

fn send_after_answer_update(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    method: &str,
) -> agent_client_protocol::Result<()> {
    connection.send_notification(SessionNotification::new(
        session_id.to_owned(),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            format!("{AFTER_ANSWER_CHUNK_PREFIX}{method}"),
        )))),
    ))
}

pub(crate) async fn handle_set_mode(
    state: SharedState,
    request: SetSessionModeRequest,
    responder: Responder<SetSessionModeResponse>,
    _connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let mut state = state.lock().await;
    if state.args.fail_set_mode {
        return responder.respond_with_error(Error::new(
            -32000,
            "placebo agent refuses session/set_mode".to_owned(),
        ));
    }
    let mode_id = request.mode_id.0.to_string();
    // Reject a mode the agent never advertised, so a mis-wired native lane
    // (wrong id on the wire) surfaces as an error rather than a silent pass.
    if !state.args.session_mode.iter().any(|id| id == &mode_id) {
        return responder.respond_with_error(Error::new(
            -32000,
            format!("unknown session mode {mode_id}"),
        ));
    }
    if state.args.expect_mode.as_deref() == Some(mode_id.as_str()) {
        state.mode_configured = true;
    }
    state
        .native_mode_applied
        .insert(request.session_id.0.to_string(), mode_id);
    responder.respond(SetSessionModeResponse::new())
}

pub(crate) async fn handle_list_sessions(
    state: SharedState,
    request: ListSessionsRequest,
    responder: Responder<ListSessionsResponse>,
    _connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let state = state.lock().await;
    if state.args.session_list_repeated_cursor {
        return responder.respond(
            ListSessionsResponse::new(Vec::new()).next_cursor(REPEATED_CURSOR.to_owned()),
        );
    }
    if state.args.session_list_paginated && request.cursor.is_none() {
        let listed_cwd = state.args.listed_cwd.to_string_lossy();
        return responder.respond(
            ListSessionsResponse::new(vec![
                listed_session(
                    LISTED_PAGE_1_SESSION_ID,
                    &listed_cwd,
                    "listed page 1",
                    LISTED_UPDATED_AT,
                )
                .meta(origin_meta()),
            ])
            .next_cursor(LIST_PAGE_2_CURSOR.to_owned()),
        );
    }
    if state.args.session_list_paginated && request.cursor.as_deref() == Some(LIST_PAGE_2_CURSOR) {
        let listed_cwd = state.args.listed_cwd.to_string_lossy();
        return responder.respond(ListSessionsResponse::new(vec![
            listed_session(
                LISTED_PAGE_2_SESSION_ID,
                &listed_cwd,
                "listed page 2",
                LISTED_PAGE_2_UPDATED_AT,
            )
            .meta(origin_meta()),
        ]));
    }

    let listed_cwd = state.args.listed_cwd.to_string_lossy();
    let mut sessions = vec![
        listed_session(
            LISTED_SESSION_ID,
            &listed_cwd,
            "listed session",
            LISTED_UPDATED_AT,
        )
        .meta(origin_meta()),
    ];
    sessions.extend(state.created_sessions.iter().map(|session| {
        SessionInfo::new(session.id.clone(), session.cwd.clone())
            .title(format!("created {}", session.id))
            .updated_at(CREATED_UPDATED_AT.to_owned())
    }));
    responder.respond(ListSessionsResponse::new(sessions))
}

pub(crate) async fn handle_set_config_option(
    state: SharedState,
    request: SetSessionConfigOptionRequest,
    responder: Responder<SetSessionConfigOptionResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let mut state = state.lock().await;
    if state.args.fail_set_config_option {
        return responder.respond_with_error(Error::new(
            -32000,
            "placebo agent refuses session/set_config_option".to_owned(),
        ));
    }
    state.config_option_values.insert(
        (
            request.session_id.0.to_string(),
            request.config_id.0.to_string(),
        ),
        request.value.clone(),
    );
    let mut refreshed = state
        .config_options(request.session_id.0.as_ref())
        .unwrap_or_default();
    if state.args.set_config_option_omits_model {
        refreshed
            .retain(|option| option.category.as_ref() != Some(&SessionConfigOptionCategory::Model));
    }
    if state.args.emit_config_option_update {
        connection.send_notification(SessionNotification::new(
            request.session_id.clone(),
            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(refreshed.clone())),
        ))?;
    }
    let responded = if state.args.set_config_option_responds_empty {
        Vec::new()
    } else {
        refreshed
    };
    responder.respond(SetSessionConfigOptionResponse::new(responded))?;
    if state.args.emit_update_after_answer {
        send_after_answer_update(
            &connection,
            request.session_id.0.as_ref(),
            "session/set_config_option",
        )?;
    }
    Ok(())
}

pub(crate) async fn handle_load_session(
    state: SharedState,
    request: LoadSessionRequest,
    responder: Responder<LoadSessionResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let replays_subagent = {
        let mut state = state.lock().await;
        state
            .opened_sessions
            .insert(request.session_id.0.to_string());
        state.args.subagent_load_replay
    };
    if !replays_subagent {
        return responder.respond(LoadSessionResponse::new());
    }
    connection.send_notification(granted_running_subagent(&request.session_id))?;
    responder.respond(LoadSessionResponse::new())?;
    connection.send_notification(subagent_update(
        &request.session_id,
        SubagentUpdate::new(subagent_of(&request.session_id)).state(idle(IdleStopReason::EndTurn)),
    ))
}

pub(crate) async fn handle_resume_session(
    state: SharedState,
    request: ResumeSessionRequest,
    responder: Responder<ResumeSessionResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let mut state = state.lock().await;
    if state.args.subagent_resume_grant {
        connection.send_notification(granted_running_subagent(&request.session_id))?;
    }
    if let Some(marker) = state.args.session_resume_stall_marker.clone() {
        drop(state);
        return connection.spawn(async move {
            let _responder_held_open = responder;
            tokio::fs::write(&marker, request.session_id.0.as_bytes())
                .await
                .map_err(Error::into_internal_error)?;
            loop {
                tokio::time::sleep(STALL_SLEEP).await;
            }
        });
    }
    state
        .opened_sessions
        .insert(request.session_id.0.to_string());
    responder.respond(
        ResumeSessionResponse::new()
            .config_options(state.config_options(request.session_id.0.as_ref())),
    )
}

pub(crate) async fn handle_close_session(
    state: SharedState,
    request: CloseSessionRequest,
    responder: Responder<CloseSessionResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let mut state = state.lock().await;
    let held = state.opened_sessions.remove(request.session_id.0.as_ref());
    if state.args.reject_unopened_session_close && !held {
        return responder.respond_with_error(
            Error::invalid_params().data(format!("unknown session \"{}\"", request.session_id.0)),
        );
    }
    if let Some(backlog) = state.args.close_session_backlog {
        let session_id = &request.session_id;
        for _ in 0..backlog {
            connection.send_notification(SessionNotification::new(
                session_id.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(FIRST_CHUNK),
                ))),
            ))?;
        }
        for notification in backgrounded_shell_call(session_id)? {
            connection.send_notification(notification)?;
        }
        connection.send_notification(agent_turn_bracket(session_id, "running")?)?;
    }
    responder.respond(CloseSessionResponse::new())
}

/// Answers `_acpStack/launch_env` with `{}` after recording its params, and every other method
/// no typed handler took as not found.
pub(crate) async fn handle_extension_request(
    state: SharedState,
    request: agent_client_protocol::UntypedMessage,
    responder: Responder<serde_json::Value>,
    _connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let record = state.lock().await.args.launch_env_record.clone();
    let Some(record) = record.filter(|_| request.method() == "_acpStack/launch_env") else {
        return responder.respond_with_error(Error::method_not_found());
    };
    tokio::fs::write(&record, request.params().to_string())
        .await
        .map_err(Error::into_internal_error)?;
    responder.respond(serde_json::json!({}))
}

pub(crate) async fn handle_delete_session(
    state: SharedState,
    _request: DeleteSessionRequest,
    responder: Responder<DeleteSessionResponse>,
    _connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    if state.lock().await.args.fail_delete_session {
        return responder.respond_with_error(Error::new(
            -32000,
            "placebo agent refuses session/delete".to_owned(),
        ));
    }
    responder.respond(DeleteSessionResponse::new())
}

pub(crate) async fn handle_fork_session(
    state: SharedState,
    request: ForkSessionRequest,
    responder: Responder<ForkSessionResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let ForkSessionRequest {
        session_id: _parent_session_id,
        cwd,
        additional_directories: _additional_directories,
        mcp_servers: _mcp_servers,
        cursor_id,
        meta,
        ..
    } = request;
    let cursor_id = cursor_id.map(|cursor_id| cursor_id.0.to_string());
    let air_message_id = meta
        .as_ref()
        .and_then(|meta| meta.get("jetbrains"))
        .and_then(|jetbrains| jetbrains.get("air"))
        .and_then(|air| air.get("fork"))
        .filter(|fork| fork.get("version").and_then(serde_json::Value::as_u64) == Some(1))
        .and_then(|fork| fork.get("messageId"))
        .and_then(serde_json::Value::as_str);
    let mut state = state.lock().await;
    if let Some(path) = state.args.fork_record.as_ref() {
        let mut line = serde_json::json!({
            "cursorId": cursor_id,
            "airMessageId": air_message_id,
        });
        if let Some(acp_stack) = meta.as_ref().and_then(|meta| meta.get("acpStack")) {
            line["acpStack"] = acp_stack.clone();
        }
        append_json_line(path, &line).map_err(Error::into_internal_error)?;
    }
    // codex-acp refuses a request naming both fork points.
    if cursor_id.is_some() && (air_message_id.is_some() || state.args.reject_fork_cursors) {
        return responder.respond_with_error(Error::invalid_params().data(format!(
            "cursor {cursor_id:?} is not a cursor of the session"
        )));
    }
    if let Some(expected) = state.args.expect_air_fork_message_id.as_deref()
        && air_message_id != Some(expected)
    {
        return responder.respond_with_error(Error::new(
            -32000,
            format!("expected AIR fork message id {expected}"),
        ));
    }
    let session_id = format!("{}{}", FIXTURE_SESSION_PREFIX, state.next_session);
    state.next_session += 1;
    state.created_sessions.push(CreatedSession {
        id: session_id.clone(),
        cwd,
    });
    state.opened_sessions.insert(session_id.clone());
    let config_options = if state.args.fork_omits_config_options {
        None
    } else {
        state.config_options(&session_id)
    };
    responder
        .respond(ForkSessionResponse::new(session_id.clone()).config_options(config_options))?;
    if state.args.emit_update_after_answer {
        send_after_answer_update(&connection, &session_id, "session/fork")?;
    }
    Ok(())
}

pub(crate) async fn handle_cancel(
    state: SharedState,
    notification: CancelNotification,
    _connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let mut state = state.lock().await;
    let session_id = notification.session_id.0.to_string();
    // Both cancel signals: the set feeds the inline finish path, the count feeds the
    // off-loop settle fixture. Only one is ever read in a given process.
    state.cancelled_sessions.insert(session_id.clone());
    *state.session_cancels.entry(session_id).or_default() += 1;
    Ok(())
}

fn listed_session(id: &str, cwd: &str, title: &str, updated_at: &str) -> SessionInfo {
    SessionInfo::new(id.to_owned(), PathBuf::from(cwd))
        .title(title.to_owned())
        .updated_at(updated_at.to_owned())
}

fn origin_meta() -> serde_json::Map<String, serde_json::Value> {
    let mut meta = serde_json::Map::new();
    meta.insert(
        "origin".to_owned(),
        serde_json::Value::String(FIXTURE_ORIGIN.to_owned()),
    );
    meta
}
