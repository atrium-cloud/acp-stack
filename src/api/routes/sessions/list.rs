use super::*;

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionsListResponse {
    sessions: Vec<SessionResponse>,
    agent_sync: SessionsAgentSyncResponse,
    /// The change-feed epoch the sessions' `change_seq` values belong to, as
    /// on `GET /v1/sessions/-/changes`.
    feed_epoch: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionsAgentSyncResponse {
    /// Whether this request ran the ACP session-list sync (`sync=true`).
    attempted: bool,
    #[schemars(extend("enum" = ["synced", "cached", "pending", "unsupported", "not_running"]))]
    status: String,
    upserted: u32,
    updated: u32,
    /// When the reported sync finished; set for `synced` and `cached`.
    /// `cached` reports the last successful sync, background or `sync=true`.
    synced_at: Option<String>,
}

impl From<SessionListSyncResult> for SessionsAgentSyncResponse {
    fn from(result: SessionListSyncResult) -> Self {
        Self {
            attempted: result.attempted,
            status: result.status.as_str().to_owned(),
            upserted: result.upserted,
            updated: result.updated,
            synced_at: result.synced_at,
        }
    }
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsListParams {
    /// Values above 1000 are silently clamped to 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
    since: Option<String>,
    until: Option<String>,
    range: Option<String>,
    #[serde(default)]
    resolve_bounds: bool,
    #[serde(default, alias = "target")]
    target_id: Option<String>,
    /// Run the ACP session-list sync before reading, instead of reporting the
    /// running agent's last successful sync.
    #[serde(default)]
    sync: bool,
    /// List the direct subagents of this session instead of the sessions that are
    /// no subagent's.
    parent_session_id: Option<String>,
    /// List every session, subagents among the roots; refused beside `parent_session_id`.
    #[serde(default)]
    include_subagents: bool,
    /// Leave out blank sessions: those created through `session/new` and never prompted.
    #[serde(default)]
    exclude_blank: bool,
}

pub(crate) async fn sessions_list_handler(
    Query(params): Query<SessionsListParams>,
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<SessionsListResponse>, StackError> {
    let limit = params.limit.min(MAX_LOGS_LIMIT);
    let now = Utc::now();
    let target = state
        .session_agent_target(params.target_id.as_deref())
        .await?;
    let agent_sync = if params.sync {
        target
            .supervisor
            .sync_listed_sessions(
                &target.target_id,
                &state.config.workspace.root,
                &state.state,
            )
            .await?
    } else {
        target.supervisor.last_listed_sessions_sync().await
    };
    let list_target_id = target.target_id.clone();
    let (sessions, mut subagents, blank_ids, mut background_tasks) = state
        .state
        .read(move |store| {
            let bounds = store.session_update_bounds()?;
            let (since, until) = resolve_session_list_bounds(&params, bounds.as_ref(), now)?;
            let sessions = store.query_sessions(crate::state::SessionFilter {
                limit,
                since: since.as_deref(),
                until: until.as_deref(),
                target_id: Some(&list_target_id),
                tree: requested_session_tree(
                    params.parent_session_id.as_deref(),
                    params.include_subagents,
                )?,
                exclude_blank: params.exclude_blank,
                ..Default::default()
            })?;
            let ids: Vec<&str> = sessions.iter().map(|session| session.id.as_str()).collect();
            let subagents = store.get_subagents(&ids)?;
            let blank_ids = if params.exclude_blank {
                Default::default()
            } else {
                store.blank_session_ids(&ids)?
            };
            let background_tasks = store.background_tasks_of(&ids)?;
            Ok((sessions, subagents, blank_ids, background_tasks))
        })
        .await?;
    let feed_epoch = state.state.feed_epoch().to_owned();
    Ok(ApiSuccess::new(SessionsListResponse {
        sessions: sessions
            .into_iter()
            .map(|session| {
                let subagent = subagents.remove(&session.id);
                let blank = blank_ids.contains(&session.id);
                let tasks = background_tasks.remove(&session.id).unwrap_or_default();
                SessionResponse::new(session, blank)
                    .with_subagent(subagent)
                    .with_background_tasks(tasks)
            })
            .collect(),
        agent_sync: agent_sync.into(),
        feed_epoch,
    }))
}

/// Smallest change-feed page. An empty page reads as "holds every change
/// through `head`", so a zero limit would hand a reader a cursor past changes
/// it never saw.
const MIN_CHANGE_FEED_LIMIT: u32 = 1;

#[derive(Deserialize, Default, schemars::JsonSchema)]
pub(crate) struct SessionsChangeFeedParams {
    /// Change position to read after; `0` reads from the start.
    #[serde(default)]
    after: u64,
    /// Clamped to 1 through 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionsChangeFeedResponse {
    /// Ascending by `change_seq`, one entry per session: its latest change.
    changes: Vec<SessionChangeResponse>,
    /// The last `change_seq` issued. A page shorter than `limit` holds every
    /// change through `head`.
    head: u64,
    /// The highest `change_seq` of a pruned deletion tombstone. A cursor
    /// below it may have missed a deletion, so the reader re-reads from `0`.
    pruned_through: u64,
    /// Minted each time the runtime process starts. A reader holding a
    /// cursor from another epoch re-reads from `0`.
    feed_epoch: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionChangeResponse {
    session_id: String,
    change_seq: u64,
    deleted: bool,
}

pub(crate) async fn sessions_change_feed_handler(
    Query(params): Query<SessionsChangeFeedParams>,
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<SessionsChangeFeedResponse>, StackError> {
    let limit = params.limit.clamp(MIN_CHANGE_FEED_LIMIT, MAX_LOGS_LIMIT);
    let after = params.after;
    let page = state
        .state
        .read(move |store| store.query_session_changes(after, limit))
        .await?;
    Ok(ApiSuccess::new(SessionsChangeFeedResponse {
        changes: page
            .changes
            .into_iter()
            .map(|change| SessionChangeResponse {
                session_id: change.session_id,
                change_seq: change.change_seq,
                deleted: change.deleted,
            })
            .collect(),
        head: page.head,
        pruned_through: page.pruned_through,
        feed_epoch: page.feed_epoch,
    }))
}

fn resolve_session_list_bounds(
    params: &SessionsListParams,
    bounds: Option<&SessionUpdateBounds>,
    now: chrono::DateTime<Utc>,
) -> Result<(Option<String>, Option<String>)> {
    let until = match params.until.as_deref() {
        Some(raw) => resolve_time_bound(Some(raw), "until", now)?,
        None if params.resolve_bounds => default_until_bound(bounds, now)?,
        None => None,
    };
    let since = match params.since.as_deref() {
        Some(raw) => resolve_time_bound(Some(raw), "since", now)?,
        None if params.resolve_bounds => bounds.map(|b| b.first_updated_at.clone()),
        None => params
            .range
            .as_deref()
            .map(|range| resolve_range_start(range, now))
            .transpose()?
            .flatten(),
    };
    Ok((since, until))
}

fn default_until_bound(
    bounds: Option<&SessionUpdateBounds>,
    now: chrono::DateTime<Utc>,
) -> Result<Option<String>> {
    let Some(bounds) = bounds else {
        return Ok(None);
    };
    if bounds.latest_status == SESSION_STATUS_ACTIVE {
        return Ok(Some(now.to_rfc3339_opts(SecondsFormat::Nanos, true)));
    }
    let latest = parse_normalized_time_bound(&bounds.latest_updated_at, "latest_updated_at")?;
    Ok(Some(
        (latest + chrono::Duration::nanoseconds(1)).to_rfc3339_opts(SecondsFormat::Nanos, true),
    ))
}

fn resolve_range_start(raw: &str, now: chrono::DateTime<Utc>) -> Result<Option<String>> {
    if raw == "all" {
        return Ok(None);
    }
    let duration = session_range_duration(raw).ok_or_else(|| StackError::InvalidParam {
        field: "range",
        reason: format!(
            "expected day, week, month, year, all, or a duration like 30m, 60d, 6mo, or 1y; got {raw}"
        ),
    })?;
    Ok(Some(resolve_duration_start(duration, "range", now)?))
}

fn session_range_duration(raw: &str) -> Option<chrono::Duration> {
    match raw {
        "day" => Some(chrono::Duration::days(1)),
        "week" => Some(chrono::Duration::weeks(1)),
        "month" => Some(chrono::Duration::days(30)),
        "year" => Some(chrono::Duration::days(365)),
        other => crate::time_util::parse_coarse_duration_suffix(other),
    }
}

fn parse_normalized_time_bound(raw: &str, field: &'static str) -> Result<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| StackError::InvalidParam {
            field,
            reason: format!("not a valid RFC3339 timestamp: {err}"),
        })
}

fn resolve_time_bound(
    raw: Option<&str>,
    field: &'static str,
    now: chrono::DateTime<Utc>,
) -> Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(Some(
            dt.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Nanos, true),
        ));
    }
    let duration = crate::time_util::parse_coarse_duration_suffix(raw).ok_or_else(|| {
        StackError::InvalidParam {
            field,
            reason: format!("not a valid RFC3339 timestamp or duration (m, h, d, w, mo, y): {raw}"),
        }
    })?;
    Ok(Some(resolve_duration_start(duration, field, now)?))
}

/// Anchor a relative duration to `now` and render the resulting lower bound as
/// a normalized RFC 3339 timestamp. Shared by the `range` and `since`/`until`
/// paths, which reject pre-epoch windows identically.
fn resolve_duration_start(
    duration: chrono::Duration,
    field: &'static str,
    now: chrono::DateTime<Utc>,
) -> Result<String> {
    let resolved =
        crate::time_util::resolve_since_after_unix_epoch(duration, now).ok_or_else(|| {
            StackError::InvalidParam {
                field,
                reason: "duration range must not begin before 1970-01-01T00:00:00Z".to_owned(),
            }
        })?;
    Ok(resolved.to_rfc3339_opts(SecondsFormat::Nanos, true))
}
