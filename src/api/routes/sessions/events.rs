use super::*;

/// A session's log holds a row per streamed chunk, a few hundred bytes each, so
/// one page carries a long turn whole where the other log routes' cap would not.
pub(crate) const MAX_SESSION_EVENTS_LIMIT: u32 = 10_000;

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsEventsParams {
    /// Values above 10000 are silently clamped to 10000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
    /// Event id to page after. Mutually exclusive with `after_seq`.
    #[serde(default)]
    after: Option<String>,
    /// Log position to page after; `0` reads from the start. Mutually
    /// exclusive with `after`.
    #[serde(default)]
    after_seq: Option<u64>,
    #[serde(default, alias = "target")]
    target_id: Option<String>,
}

impl SessionsEventsParams {
    fn cursor(&self) -> Result<Option<SessionEventCursor>> {
        match (&self.after, self.after_seq) {
            (Some(_), Some(_)) => Err(StackError::InvalidParam {
                field: "after",
                reason: "pass either `after` or `after_seq`, not both".to_owned(),
            }),
            (Some(event_id), None) => Ok(Some(SessionEventCursor::EventId(event_id.clone()))),
            (None, Some(seq)) => Ok(Some(SessionEventCursor::Seq(seq))),
            (None, None) => Ok(None),
        }
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionsEventsResponse {
    events: Vec<LogEventJson>,
}

pub(crate) async fn sessions_events_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsEventsParams>,
) -> std::result::Result<ApiSuccess<SessionsEventsResponse>, StackError> {
    let limit = params.limit.min(MAX_SESSION_EVENTS_LIMIT);
    let cursor = params.cursor()?;
    let events = state
        .state
        .read(move |store| {
            let record = store.require_live_session(&id)?;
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
            store.query_session_events(&id, cursor.as_ref(), limit)
        })
        .await?;
    Ok(ApiSuccess::new(SessionsEventsResponse {
        events: events.into_iter().map(LogEventJson::from).collect(),
    }))
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SessionAnnotationBody {
    /// The agent's own id for the session, as `agent_session_id` on the session object.
    agent_session_id: String,
    /// A dotted lowercase name of two or more segments, such as `thekit.schedule`; at
    /// most 64 bytes.
    kind: String,
    /// A JSON object, at most 16 KiB serialized.
    data: serde_json::Value,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionAnnotationResponse {
    session_id: String,
    event: LogEventJson,
}

pub(crate) async fn sessions_annotation_handler(
    State(state): State<AppState>,
    Json(body): Json<SessionAnnotationBody>,
) -> std::result::Result<ApiSuccess<SessionAnnotationResponse>, StackError> {
    // One write job resolves the turn and appends, so no settle lands between them.
    let event = state
        .state
        .write(move |store| {
            store.append_session_annotation(&body.agent_session_id, &body.kind, body.data)
        })
        .await?;
    let session_id = event
        .session_id
        .clone()
        .ok_or_else(|| StackError::StateAccessFailed {
            reason: "an appended session annotation carries no session id".to_owned(),
        })?;
    Ok(ApiSuccess::new(SessionAnnotationResponse {
        session_id,
        event: LogEventJson::from(event),
    }))
}

pub(crate) async fn sessions_changes_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsTargetParams>,
) -> std::result::Result<ApiSuccess<SessionChangesSnapshot>, StackError> {
    resolved_stored_target_id(&state, &id, params.target_id.as_deref()).await?;
    let snapshot = state.session_changes.snapshot(&id).await;
    Ok(ApiSuccess::new(snapshot))
}

/// Max number of recent events returned by the snapshot endpoint. Chosen to
/// fit a typical reconnect bootstrap (one prompt-turn's worth of updates)
/// without bloating the response; callers that need more should follow up
/// with `GET /v1/sessions/{id}/events` paginated by cursor.
const SNAPSHOT_RECENT_EVENTS_LIMIT: u32 = 50;

/// Max number of in-flight prompts surfaced in a snapshot. Normal sessions
/// have one in-flight prompt at a time; the cap is defense-in-depth against
/// pathological cases (e.g. a misbehaving client submitting faster than
/// settles) so the snapshot stays bounded.
const SNAPSHOT_IN_FLIGHT_PROMPTS_CAP: usize = 25;

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionSnapshotResponse {
    session: SessionResponse,
    in_flight_prompts: Vec<PromptStatusResponse>,
    last_event_id: Option<String>,
    recent_events: Vec<LogEventJson>,
    /// Slash commands the agent last advertised for this session via ACP
    /// `available_commands_update` (latest-wins). Empty when nothing has been
    /// advertised; may be stale until the agent re-advertises.
    available_commands: Vec<AvailableCommandResponse>,
}

pub(crate) async fn sessions_snapshot_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<SessionsTargetParams>,
) -> std::result::Result<ApiSuccess<SessionSnapshotResponse>, StackError> {
    let (session, subagent, blank, background_tasks, in_flight, recent) = state
        .state
        .read(move |store| {
            let session = store.require_live_session(&id)?;
            if let Some(asserted) = params.target_id.as_deref()
                && asserted != session.target_id
            {
                return Err(StackError::InvalidParam {
                    field: "target",
                    reason: format!(
                        "session `{}` belongs to target `{}`, not `{asserted}`",
                        session.id, session.target_id
                    ),
                });
            }
            let subagent = store.get_subagent(&id)?;
            let blank = store.is_session_blank(&id)?;
            let background_tasks = store.session_background_tasks(&id)?;
            let in_flight = store.in_flight_prompts_for_session(&id)?;
            let recent = store.latest_session_events(&id, SNAPSHOT_RECENT_EVENTS_LIMIT)?;
            Ok((
                session,
                subagent,
                blank,
                background_tasks,
                in_flight,
                recent,
            ))
        })
        .await?;
    let available_commands = stored_available_commands(&session.metadata_json)
        .map(|stored| {
            stored
                .commands
                .into_iter()
                .map(AvailableCommandResponse::from)
                .collect()
        })
        .unwrap_or_default();
    // `latest_session_events` returns newest-first, so the next cursor is at the head of the slice.
    let last_event_id = recent.first().map(|event| event.id.clone());
    let recent_events = recent.into_iter().map(LogEventJson::from).collect();
    let in_flight_prompts = in_flight
        .into_iter()
        .take(SNAPSHOT_IN_FLIGHT_PROMPTS_CAP)
        .map(PromptStatusResponse::from)
        .collect();
    Ok(ApiSuccess::new(SessionSnapshotResponse {
        session: SessionResponse::new(session, blank)
            .with_subagent(subagent)
            .with_background_tasks(background_tasks),
        in_flight_prompts,
        last_event_id,
        recent_events,
        available_commands,
    }))
}
