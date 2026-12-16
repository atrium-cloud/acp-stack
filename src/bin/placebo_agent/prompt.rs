use super::*;

pub(crate) async fn handle_prompt(
    state: SharedState,
    request: PromptRequest,
    responder: Responder<PromptResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    // Captured before any await that could observe a cancel: a `session/cancel` counts
    // against this turn only if it arrives after this point, which is what lets a later
    // turn on the same session shrug off a cancel aimed at an earlier one.
    let (args, start_cancels, session_opened) = {
        let state = state.lock().await;
        (
            state.args.clone(),
            state.cancel_count(request.session_id.0.as_ref()),
            state
                .opened_sessions
                .contains(request.session_id.0.as_ref()),
        )
    };
    if args.reject_unopened_session_prompt && !session_opened {
        return responder.respond_with_error(
            Error::invalid_params().data(format!("unknown session \"{}\"", request.session_id.0)),
        );
    }
    // `--announce-fork-cursors` requires the message id the cursor is anchored after.
    let fork_cursor = state
        .lock()
        .await
        .fork_cursor_for_next_prompt(request.session_id.0.as_ref())
        .zip(args.agent_message_id.clone());
    // Announced at intake, before the turn can fail, as the vendor adapters do.
    if !args.fork_cursors_at_settle
        && let Some((cursor_id, anchored_after)) = fork_cursor.clone()
    {
        connection.send_notification(fork_cursor_update(&request, anchored_after, cursor_id))?;
    }
    if args.prompt_error {
        return responder.respond_with_error(Error::new(-32000, "fake prompt failure"));
    }
    if let Some(message) = args.prompt_inference_error {
        return responder.respond_with_error(Error::new(-32000, message));
    }
    if args.request_permission_then_cancel {
        let permission_request = RequestPermissionRequest::new(
            request.session_id.clone(),
            ToolCallUpdate::new("tool_permission_cancel", ToolCallUpdateFields::new()),
            vec![PermissionOption::new(
                "allow",
                "Allow",
                PermissionOptionKind::AllowOnce,
            )],
        );
        let permission = connection.send_request(permission_request);
        permission.cancel()?;
        let state_for_task = Arc::clone(&state);
        return connection.spawn(async move {
            let Some(error) = permission.block_task().await.err() else {
                return responder.respond_with_error(Error::new(
                    -32000,
                    "cancelled permission returned a successful response",
                ));
            };
            if error.code != agent_client_protocol::ErrorCode::REQUEST_CANCELLED {
                return responder.respond_with_error(Error::new(
                    -32000,
                    format!("cancelled permission returned error {}", error.code),
                ));
            }
            finish_prompt(state_for_task, request, responder).await
        });
    }
    {
        let state = state.lock().await;
        if state.args.expect_mode.is_some() && !state.mode_configured {
            return responder
                .respond_with_error(Error::new(-32000, "expected session mode before prompt"));
        }
        for spec in &state.args.expect_config_option {
            // A malformed spec is reported rather than skipped, so a typo fails the
            // asserting test instead of silently passing it.
            let Some((config_id, expected)) = spec.split_once('=') else {
                return responder.respond_with_error(Error::new(
                    -32000,
                    format!("malformed --expect-config-option `{spec}`"),
                ));
            };
            let applied = matches!(
                state.config_option_values.get(&(
                    request.session_id.0.to_string(),
                    config_id.to_owned(),
                )),
                Some(SessionConfigOptionValue::ValueId { value }) if value.0.as_ref() == expected
            );
            if !applied {
                return responder.respond_with_error(Error::new(
                    -32000,
                    format!("expected config option `{config_id}` = `{expected}` before prompt"),
                ));
            }
        }
    }
    if prompt_contains_testflight_marker(&request) {
        let write_allowed = {
            let state = state.lock().await;
            state.testflight_write_allowed(request.session_id.0.as_ref())
        };
        if write_allowed {
            tokio::fs::write(TESTFLIGHT_MARKER, TESTFLIGHT_CONTENT)
                .await
                .map_err(Error::into_internal_error)?;
        }
    }
    if !args.prompt_silent {
        let chunks: &[&str] = if args.prompt_stall_after_update {
            &[FIRST_CHUNK]
        } else {
            &[FIRST_CHUNK, SECOND_CHUNK]
        };
        for text in chunks {
            let mut chunk = ContentChunk::new(ContentBlock::Text(TextContent::new(*text)));
            // An adapter that owns its transcript ids stamps them here; it is
            // the only place acp-stack can learn one.
            if let Some(agent_message_id) = args.agent_message_id.as_deref() {
                chunk = chunk.message_id(MessageId::new(agent_message_id));
            }
            connection.send_notification(SessionNotification::new(
                request.session_id.clone(),
                SessionUpdate::AgentMessageChunk(chunk),
            ))?;
        }
    }
    if args.fork_cursors_at_settle
        && let Some((cursor_id, anchored_after)) = fork_cursor
    {
        connection.send_notification(fork_cursor_update(&request, anchored_after, cursor_id))?;
    }
    // The two off-loop branches below keep the dispatch loop free, so the
    // client's `session/cancel` is processed while the turn is still open.
    // An inline await (as `--prompt-stall-after-update` does) would park the
    // loop instead and the notification would never be read.
    let fields = ResponseFields::from_args(&args);
    if args.announce_subagent {
        return delegate_to_subagent(state, &args, start_cancels, request, responder, connection)
            .await;
    }
    if args.prompt_await_permission {
        let rounds = args.prompt_await_permission_rounds;
        let permission_connection = connection.clone();
        return connection.spawn(async move {
            let mut outcome = RequestPermissionOutcome::Cancelled;
            for round in 0..rounds {
                let permission_request = RequestPermissionRequest::new(
                    request.session_id.clone(),
                    ToolCallUpdate::new(
                        format!("tool_permission_await_{round}"),
                        ToolCallUpdateFields::new(),
                    ),
                    vec![PermissionOption::new(
                        "allow",
                        "Allow",
                        PermissionOptionKind::AllowOnce,
                    )],
                );
                let permission = permission_connection.send_request(permission_request);
                // The only thing that ends this turn is the client's answer: an
                // adapter parked on a permission cannot act on `session/cancel`
                // until the outstanding request is resolved.
                outcome = match permission.block_task().await {
                    Ok(response) => response.outcome,
                    // A client that cancels the request itself reports `-32800`,
                    // which carries the same meaning as the cancelled outcome.
                    Err(error)
                        if error.code == agent_client_protocol::ErrorCode::REQUEST_CANCELLED =>
                    {
                        RequestPermissionOutcome::Cancelled
                    }
                    Err(error) => return responder.respond_with_error(error),
                };
            }
            let stop_reason = match outcome {
                RequestPermissionOutcome::Cancelled => StopReason::Cancelled,
                _ => StopReason::EndTurn,
            };
            respond_to_prompt(responder, stop_reason, fields)
        });
    }
    if args.prompt_never_settle {
        return connection.spawn(async move {
            let _responder_held_open = responder;
            loop {
                tokio::time::sleep(STALL_SLEEP).await;
            }
        });
    }
    if args.prompt_tool_call_then_exit {
        connection.send_notification(execute_tool_call_started(&request.session_id))?;
        return connection.spawn(async move {
            let _responder_held_open = responder;
            tokio::time::sleep(TOOL_CALL_EXIT_DELAY).await;
            std::process::exit(TOOL_CALL_EXIT_STATUS);
        });
    }
    if let Some(hold_ms) = args.prompt_tool_call_hold_ms {
        connection.send_notification(execute_tool_call_started(&request.session_id))?;
        let state_for_task = Arc::clone(&state);
        let tool_connection = connection.clone();
        return connection.spawn(async move {
            tokio::time::sleep(Duration::from_millis(hold_ms)).await;
            tool_connection.send_notification(SessionNotification::new(
                request.session_id.clone(),
                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    TOOL_CALL_ID,
                    ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
                )),
            ))?;
            finish_prompt(state_for_task, request, responder).await
        });
    }
    if let Some(delay_ms) = args.prompt_settle_cancel_after_ms {
        let state_for_task = Arc::clone(&state);
        return connection.spawn(async move {
            cancel_aimed_at(&state_for_task, &request.session_id, start_cancels).await;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            respond_to_prompt(responder, StopReason::Cancelled, fields)
        });
    }
    if args.prompt_stall_after_update {
        loop {
            tokio::time::sleep(STALL_SLEEP).await;
        }
    }
    if let Some(delay_ms) = args.prompt_response_delay_ms {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    }
    if let Some(message) = args.prompt_inference_error_after_update {
        return responder.respond_with_error(Error::new(-32000, message));
    }
    // The client probes send requests back to the client, so they must run off the event loop:
    // block_task inside a handler deadlocks.
    let probe_requested = args.terminal_command.is_some()
        || args.terminal_release_unknown
        || args.fs_write_path.is_some()
        || args.fs_read_path.is_some();
    if probe_requested {
        let (terminal_advertised, fs_advertised) = {
            let state = state.lock().await;
            let caps = state.client_capabilities.as_ref();
            (
                caps.is_some_and(|caps| caps.terminal),
                caps.is_some_and(|caps| caps.fs.read_text_file && caps.fs.write_text_file),
            )
        };
        let state_for_task = Arc::clone(&state);
        let probe_connection = connection.clone();
        return connection.spawn(async move {
            let terminal_report = run_terminal_probe(
                &args,
                &request.session_id,
                &probe_connection,
                terminal_advertised,
            )
            .await;
            let report = match terminal_report {
                Ok(mut report) => {
                    match run_fs_probe(&args, &request.session_id, &probe_connection, fs_advertised)
                        .await
                    {
                        Ok(fs_report) => {
                            report.extend(fs_report);
                            report
                        }
                        Err(error) => return responder.respond_with_error(error),
                    }
                }
                Err(error) => return responder.respond_with_error(error),
            };
            let report = serde_json::Value::Object(report);
            probe_connection.send_notification(SessionNotification::new(
                request.session_id.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(format!("terminal-report:{report}")),
                ))),
            ))?;
            finish_prompt(state_for_task, request, responder).await
        });
    }
    let session_id = request.session_id.clone();
    if args.background_terminal {
        for notification in backgrounded_shell_call(&session_id)? {
            connection.send_notification(notification)?;
        }
    }
    finish_prompt(state, request, responder).await?;
    if let Some(exit_after_ms) = args.background_terminal_exit_after_ms {
        let exit_connection = connection.clone();
        let session_id = session_id.clone();
        connection.spawn(async move {
            tokio::time::sleep(Duration::from_millis(exit_after_ms)).await;
            exit_connection.send_notification(placebo_notification(
                &session_id,
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": BACKGROUND_TOOL_CALL_ID,
                    "_meta": { "terminal_exit": {
                        "terminal_id": BACKGROUND_TOOL_CALL_ID, "exit_code": 0, "signal": null
                    } }
                }),
            )?)
        })?;
    }
    if let Some(hold_ms) = args.agent_turn_hold_ms {
        let turn_connection = connection.clone();
        connection.spawn(async move {
            turn_connection.send_notification(agent_turn_bracket(&session_id, "running")?)?;
            turn_connection.send_notification(SessionNotification::new(
                session_id.clone(),
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                    TextContent::new(AGENT_TURN_CHUNK),
                ))),
            ))?;
            tokio::time::sleep(Duration::from_millis(hold_ms)).await;
            turn_connection.send_notification(agent_turn_bracket(&session_id, "ended")?)
        })?;
    }
    Ok(())
}

/// The `session_info_update` that brackets a turn the agent started itself, as pi-acp sends it.
pub(crate) fn agent_turn_bracket(
    session_id: &SessionId,
    state: &str,
) -> agent_client_protocol::Result<SessionNotification> {
    placebo_notification(
        session_id,
        serde_json::json!({
            "sessionUpdate": "session_info_update",
            "_meta": { "acpStack": { "agentTurn": { "state": state } } }
        }),
    )
}

/// A notification of `update`, written as pi-acp sends it.
fn placebo_notification(
    session_id: &SessionId,
    update: serde_json::Value,
) -> agent_client_protocol::Result<SessionNotification> {
    serde_json::from_value(serde_json::json!({ "sessionId": session_id.0, "update": update }))
        .map_err(Error::into_internal_error)
}

/// `--background-terminal`'s shell call, opened and then moved to the background.
pub(crate) fn backgrounded_shell_call(
    session_id: &SessionId,
) -> agent_client_protocol::Result<[SessionNotification; 2]> {
    Ok([
        placebo_notification(
            session_id,
            serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": BACKGROUND_TOOL_CALL_ID,
                "title": BACKGROUND_COMMAND,
                "kind": "execute",
                "status": "in_progress",
                "_meta": { "terminal_info": {
                    "terminal_id": BACKGROUND_TOOL_CALL_ID, "cwd": DEFAULT_CWD
                } }
            }),
        )?,
        placebo_notification(
            session_id,
            serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": BACKGROUND_TOOL_CALL_ID,
                "status": "completed",
                "_meta": { "acpStack": { "backgrounded": true } }
            }),
        )?,
    ])
}

/// Wait for a cancel aimed at this turn: one that arrives after it started, lifting the
/// session's count past the value captured at start. The check is non-consuming and
/// epoch-gated, so every turn parked at cancel time settles while a turn that starts
/// later does not inherit that cancel.
async fn cancel_aimed_at(state: &SharedState, session_id: &SessionId, start_cancels: u64) {
    while !state
        .lock()
        .await
        .cancelled_since(session_id.0.as_ref(), start_cancels)
    {
        tokio::time::sleep(CANCEL_WAIT_POLL_INTERVAL).await;
    }
}

/// `--announce-subagent`: the turn delegates to `<session>:subagent` and ends once the
/// subagent reports idle.
async fn delegate_to_subagent(
    state: SharedState,
    args: &AcpArgs,
    start_cancels: u64,
    request: PromptRequest,
    responder: Responder<PromptResponse>,
    connection: ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    // An adapter announces subagents only to a client that advertised them.
    if !state.lock().await.client_advertised_subagents() {
        return responder.respond_with_error(Error::new(
            -32000,
            "client did not advertise the subagents capability",
        ));
    }
    let parent = request.session_id.clone();
    let child = subagent_of(&parent);
    connection.send_notification(granted_running_subagent(&parent))?;
    connection.send_notification(subagent_chunk(&child))?;
    if args.subagent_plan {
        let prompt_ordinal = state
            .lock()
            .await
            .prompt_counts
            .get(parent.0.as_ref())
            .copied()
            .unwrap_or_default();
        connection.send_notification(subagent_plan(&child, prompt_ordinal)?)?;
    }
    if args.subagent_nested {
        let grandchild = subagent_of(&child);
        connection.send_notification(subagent_update(
            &child,
            SubagentUpdate::new(grandchild.clone())
                .state(StateUpdate::Running(RunningStateUpdate::new())),
        ))?;
        connection.send_notification(subagent_chunk(&grandchild))?;
        connection.send_notification(subagent_update(
            &child,
            SubagentUpdate::new(grandchild).state(idle(IdleStopReason::EndTurn)),
        ))?;
    }
    if !args.subagent_permission {
        connection.send_notification(subagent_update(
            &parent,
            SubagentUpdate::new(child).state(idle(IdleStopReason::EndTurn)),
        ))?;
        return finish_prompt(state, request, responder).await;
    }
    let fields = ResponseFields::from_args(args);
    let child_start_cancels = state.lock().await.cancel_count(child.0.as_ref());
    let task_connection = connection.clone();
    connection.spawn(async move {
        let permission = task_connection.send_request(RequestPermissionRequest::new(
            child.clone(),
            ToolCallUpdate::new(SUBAGENT_TOOL_CALL_ID, ToolCallUpdateFields::new()),
            vec![PermissionOption::new(
                "allow",
                "Allow",
                PermissionOptionKind::AllowOnce,
            )],
        ));
        let mut answer = std::pin::pin!(permission.block_task());
        let parent_cancelled = tokio::select! {
            answered = &mut answer => match answered {
                Ok(_) => false,
                Err(error) => return responder.respond_with_error(error),
            },
            () = cancel_aimed_at(&state, &parent, start_cancels) => true,
        };
        if !parent_cancelled {
            // A cancel aimed at the subagent alone ends its work; the parent's turn goes on.
            let stop_reason = if state
                .lock()
                .await
                .cancelled_since(child.0.as_ref(), child_start_cancels)
            {
                IdleStopReason::Cancelled
            } else {
                IdleStopReason::EndTurn
            };
            task_connection.send_notification(subagent_update(
                &parent,
                SubagentUpdate::new(child).state(idle(stop_reason)),
            ))?;
            return respond_to_prompt(responder, StopReason::EndTurn, fields);
        }
        // The parent's cancel ends the work it waits on. The subagent reports that and
        // leaves its request open: settling it is the client's part.
        task_connection.send_notification(subagent_update(
            &parent,
            SubagentUpdate::new(child).state(idle(IdleStopReason::Cancelled)),
        ))?;
        match answer.await {
            Ok(response) if matches!(response.outcome, RequestPermissionOutcome::Cancelled) => {
                respond_to_prompt(responder, StopReason::Cancelled, fields)
            }
            Ok(_) => responder.respond_with_error(Error::new(
                -32000,
                "the client granted a cancelled subagent's permission",
            )),
            Err(error) => responder.respond_with_error(error),
        }
    })
}

pub(crate) fn subagent_of(session_id: &SessionId) -> SessionId {
    SessionId::new(format!("{}{SUBAGENT_SESSION_SUFFIX}", session_id.0))
}

pub(crate) fn subagent_update(parent: &SessionId, update: SubagentUpdate) -> SessionNotification {
    SessionNotification::new(parent.clone(), SessionUpdate::SubagentUpdate(update))
}

/// `parent`'s subagent reported running, with a cancel grant.
pub(crate) fn granted_running_subagent(parent: &SessionId) -> SessionNotification {
    subagent_update(
        parent,
        SubagentUpdate::new(subagent_of(parent))
            .title(SUBAGENT_TITLE.to_owned())
            .capabilities(
                SubagentSessionCapabilities::new().cancel(SessionCancelCapabilities::new()),
            )
            .state(StateUpdate::Running(RunningStateUpdate::new())),
    )
}

/// `--subagent-plan`'s `plan` update at the root's `prompt_ordinal`th prompt.
fn subagent_plan(
    session_id: &SessionId,
    prompt_ordinal: u64,
) -> agent_client_protocol::Result<SessionNotification> {
    let stage = (prompt_ordinal.saturating_sub(1) as usize).min(SUBAGENT_PLAN_STAGES.len() - 1);
    let entries: Vec<serde_json::Value> = SUBAGENT_PLAN_STAGES[stage]
        .iter()
        .enumerate()
        .map(|(index, status)| {
            serde_json::json!({
                "content": format!("step {}", index + 1),
                "priority": SUBAGENT_PLAN_PRIORITY,
                "status": status,
            })
        })
        .collect();
    placebo_notification(
        session_id,
        serde_json::json!({ "sessionUpdate": "plan", "entries": entries }),
    )
}

fn subagent_chunk(session_id: &SessionId) -> SessionNotification {
    SessionNotification::new(
        session_id.clone(),
        SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
            SUBAGENT_CHUNK,
        )))),
    )
}

pub(crate) fn idle(stop_reason: IdleStopReason) -> StateUpdate {
    StateUpdate::Idle(IdleStateUpdate::new().stop_reason(stop_reason))
}

fn execute_tool_call_started(session_id: &SessionId) -> SessionNotification {
    SessionNotification::new(
        session_id.clone(),
        SessionUpdate::ToolCall(
            ToolCall::new(TOOL_CALL_ID, TOOL_CALL_TITLE)
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress),
        ),
    )
}

/// ACP v1 reports no live prompt, so the cursor before it is anchored after the last
/// entity ahead of it: the previous turn's message, which every turn stamps alike.
fn fork_cursor_update(
    request: &PromptRequest,
    anchored_after: String,
    cursor_id: String,
) -> SessionNotification {
    let anchor = CursorMessageAnchor::new(anchored_after, CursorAnchorPosition::After);
    SessionNotification::new(
        request.session_id.clone(),
        SessionUpdate::CursorUpdate(
            CursorUpdate::new(cursor_id)
                .anchor(CursorAnchor::AgentMessage(anchor))
                .capabilities(CursorCapabilities::new().fork(CursorForkCapabilities::new())),
        ),
    )
}

async fn finish_prompt(
    state: SharedState,
    request: PromptRequest,
    responder: Responder<PromptResponse>,
) -> agent_client_protocol::Result<()> {
    // The inline path consumes a pending cancel: a cancel with no live turn is claimed
    // by the next turn to complete and removed, so it settles this turn as cancelled
    // without leaking onto the one after. The off-loop settle fixture uses the epoch
    // count instead; the two modes never run in the same process.
    let (stop_reason, fields) = {
        let mut state = state.lock().await;
        let fields = ResponseFields {
            cursor_id: state.response_cursor_id(request.session_id.0.as_ref()),
            ..ResponseFields::from_args(&state.args)
        };
        let stop_reason = if state
            .cancelled_sessions
            .remove(request.session_id.0.as_ref())
        {
            StopReason::Cancelled
        } else {
            StopReason::EndTurn
        };
        (stop_reason, fields)
    };
    respond_to_prompt(responder, stop_reason, fields)
}

/// The optional parts of a `PromptResponse`, fixed per process by the CLI flags.
struct ResponseFields {
    usage: Option<Usage>,
    /// `--response-cursor-ids`, carried as `_meta.acpStack.promptCursorId`.
    cursor_id: Option<String>,
}

impl ResponseFields {
    fn from_args(args: &AcpArgs) -> Self {
        Self {
            usage: args.prompt_usage.clone(),
            cursor_id: None,
        }
    }
}

fn respond_to_prompt(
    responder: Responder<PromptResponse>,
    stop_reason: StopReason,
    fields: ResponseFields,
) -> agent_client_protocol::Result<()> {
    let meta = fields.cursor_id.map(|cursor_id| {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "acpStack".to_owned(),
            serde_json::json!({ "promptCursorId": cursor_id }),
        );
        meta
    });
    responder.respond(
        PromptResponse::new(stop_reason)
            .usage(fields.usage)
            .meta(meta),
    )
}

fn prompt_contains_testflight_marker(request: &PromptRequest) -> bool {
    request
        .prompt
        .iter()
        .any(content_contains_testflight_marker)
}

fn content_contains_testflight_marker(content: &ContentBlock) -> bool {
    match content {
        ContentBlock::Text(text) => text.text.contains(TESTFLIGHT_MARKER),
        ContentBlock::ResourceLink(link) => {
            link.uri.contains(TESTFLIGHT_MARKER) || link.name.contains(TESTFLIGHT_MARKER)
        }
        ContentBlock::Resource(_) => false,
        ContentBlock::Image(_) | ContentBlock::Audio(_) => false,
        _ => false,
    }
}
