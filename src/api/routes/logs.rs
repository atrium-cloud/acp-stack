use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

use super::super::core::AppState;
use crate::envelope::ApiSuccess;
use crate::error::StackError;
use crate::state::{AuthFailureFilter, EventFilter, LogOrder, SecurityCategory};

// === CONSTANTS ===

/// Per-request cap on `GET /v1/logs/events?limit=`. An authenticated session
/// could otherwise request billions of rows and turn a log query into a
/// memory-pressure attack. Operators with longer-tail queries should page.
pub(super) const MAX_LOGS_LIMIT: u32 = 1000;

/// Accepted operator-facing values for the `order=` query parameter.
const ORDER_ASC: &str = "asc";
const ORDER_DESC: &str = "desc";

#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct LogsEventsParams {
    /// Values above 1000 are silently clamped to 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
    level: Option<String>,
    kind: Option<String>,
    source: Option<String>,
    session_id: Option<String>,
    command_id: Option<String>,
    permission_id: Option<String>,
    #[schemars(extend("enum" = ["rate_limit", "origin_cors", "ip_block", "oversized_request", null]))]
    category: Option<String>,
    since: Option<String>,
    until: Option<String>,
    after: Option<String>,
    #[schemars(extend("enum" = ["asc", "desc", null]))]
    order: Option<String>,
}

pub(super) fn default_logs_limit() -> u32 {
    100
}

/// Split a `kind` query param into either an exact match or a dotted prefix.
/// A trailing `.` (e.g. `command.`) is treated as a prefix; anything else is
/// matched exactly.
pub(super) fn split_kind_filter(kind: Option<&str>) -> (Option<&str>, Option<&str>) {
    match kind {
        Some(k) if k.ends_with('.') => (None, Some(k)),
        Some(k) => (Some(k), None),
        None => (None, None),
    }
}

/// Parse the `?order=` query parameter. Absent value defaults to `Desc` to
/// preserve the pre-existing newest-first contract; unknown labels surface as
/// 4xx so clients learn about typos instead of silently getting the default.
pub(super) fn parse_order(raw: Option<&str>) -> Result<LogOrder, StackError> {
    match raw {
        None => Ok(LogOrder::Desc),
        Some(value) => match value {
            ORDER_DESC => Ok(LogOrder::Desc),
            ORDER_ASC => Ok(LogOrder::Asc),
            other => Err(StackError::InvalidParam {
                field: "order",
                reason: format!("expected `{ORDER_ASC}` or `{ORDER_DESC}`; got `{other}`"),
            }),
        },
    }
}

/// Parse the `?category=` query parameter when present, returning `None` when
/// absent so callers can leave the filter unconstrained.
pub(super) fn parse_security_category(
    raw: Option<&str>,
) -> Result<Option<SecurityCategory>, StackError> {
    match raw {
        None => Ok(None),
        Some(value) => SecurityCategory::from_str(value).map(Some),
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct LogsEventsResponse {
    events: Vec<LogEventJson>,
    next_cursor: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct LogEventJson {
    id: String,
    created_at: String,
    /// Conventionally `info`, `warn`, `error`, or `debug`. Open set: the event
    /// writer accepts any label.
    level: String,
    /// Dotted namespace (e.g. `command.started`). Open set; filterable by
    /// exact match, or by prefix when the filter ends in `.`.
    kind: String,
    message: String,
    payload_json: String,
    /// Conventionally `system`, `api`, `acp`, `command`, `permission`, `cli`,
    /// or `local`. Open set: nothing enforces the named constants.
    source: String,
    /// Position in the owning session's log, contiguous from 1. `null` on
    /// rows without a session scope.
    seq: Option<u64>,
}

impl From<crate::state::Event> for LogEventJson {
    fn from(e: crate::state::Event) -> Self {
        Self {
            id: e.id,
            created_at: e.created_at,
            level: e.level,
            kind: e.kind,
            message: e.message,
            payload_json: e.payload_json,
            source: e.source,
            seq: e.seq,
        }
    }
}

pub(crate) async fn logs_events_handler(
    Query(params): Query<LogsEventsParams>,
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<LogsEventsResponse>, StackError> {
    let limit = params.limit.min(MAX_LOGS_LIMIT);
    let order = parse_order(params.order.as_deref())?;
    let security_category = parse_security_category(params.category.as_deref())?;
    let events = state
        .state
        .read(move |store| {
            let (kind_exact, kind_prefix) = split_kind_filter(params.kind.as_deref());
            store.query_events(EventFilter {
                limit,
                level: params.level.as_deref(),
                kind: kind_exact,
                kind_prefix,
                source: params.source.as_deref(),
                session_id: params.session_id.as_deref(),
                command_id: params.command_id.as_deref(),
                permission_id: params.permission_id.as_deref(),
                security_category,
                since: params.since.as_deref(),
                until: params.until.as_deref(),
                after_id: params.after.as_deref(),
                order,
            })
        })
        .await?;
    let next_cursor = paging_cursor(&events, limit);
    let events = events.into_iter().map(LogEventJson::from).collect();
    Ok(ApiSuccess::new(LogsEventsResponse {
        events,
        next_cursor,
    }))
}

/// Return the cursor for the next page when `rows` saturated `limit`. When the
/// caller asked for `limit` rows and we returned fewer, there is no next page.
pub(super) fn paging_cursor<T>(rows: &[T], limit: u32) -> Option<String>
where
    T: HasRowId,
{
    if (rows.len() as u32) < limit {
        return None;
    }
    rows.last().map(|row| row.row_id().to_owned())
}

pub(super) trait HasRowId {
    fn row_id(&self) -> &str;
}

impl HasRowId for crate::state::Event {
    fn row_id(&self) -> &str {
        &self.id
    }
}

impl HasRowId for crate::state::SessionRecord {
    fn row_id(&self) -> &str {
        &self.id
    }
}

impl HasRowId for crate::state::CommandRecord {
    fn row_id(&self) -> &str {
        &self.id
    }
}

impl HasRowId for crate::state::AuthFailure {
    fn row_id(&self) -> &str {
        &self.id
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct LogsSessionsResponse {
    sessions: Vec<SessionLogJson>,
    next_cursor: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionLogJson {
    id: String,
    created_at: String,
    updated_at: String,
    #[schemars(extend("enum" = ["active", "available", "closed"]))]
    status: String,
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct LogsSessionsParams {
    /// Values above 1000 are silently clamped to 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
    since: Option<String>,
    until: Option<String>,
    status: Option<String>,
    after: Option<String>,
    #[schemars(extend("enum" = ["asc", "desc", null]))]
    order: Option<String>,
}

pub(crate) async fn logs_sessions_handler(
    Query(params): Query<LogsSessionsParams>,
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<LogsSessionsResponse>, StackError> {
    let limit = params.limit.min(MAX_LOGS_LIMIT);
    let order = parse_order(params.order.as_deref())?;
    let sessions = state
        .state
        .read(move |store| {
            store.query_sessions(crate::state::SessionFilter {
                limit,
                since: params.since.as_deref(),
                until: params.until.as_deref(),
                status: params.status.as_deref(),
                after_id: params.after.as_deref(),
                target_id: None,
                tree: crate::state::SessionTree::All,
                exclude_blank: false,
                order,
            })
        })
        .await?;
    let next_cursor = paging_cursor(&sessions, limit);
    Ok(ApiSuccess::new(LogsSessionsResponse {
        sessions: sessions
            .into_iter()
            .map(|session| SessionLogJson {
                id: session.id,
                created_at: session.created_at,
                updated_at: session.updated_at,
                status: session.status,
            })
            .collect(),
        next_cursor,
    }))
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct LogsLimitParams {
    /// Values above 1000 are silently clamped to 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    pub(super) limit: u32,
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct LogsCommandsParams {
    /// Values above 1000 are silently clamped to 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
    since: Option<String>,
    until: Option<String>,
    status: Option<String>,
    terminal_id: Option<String>,
    after: Option<String>,
    #[schemars(extend("enum" = ["asc", "desc", null]))]
    order: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct LogsCommandsResponse {
    commands: Vec<CommandLogJson>,
    next_cursor: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct CommandLogJson {
    id: String,
    created_at: String,
    updated_at: String,
    #[schemars(extend("enum" = ["pending", "running", "exited", "failed", "cancelled"]))]
    status: String,
    command: String,
    exit_status: Option<i64>,
}

pub(crate) async fn logs_commands_handler(
    Query(params): Query<LogsCommandsParams>,
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<LogsCommandsResponse>, StackError> {
    let limit = params.limit.min(MAX_LOGS_LIMIT);
    let order = parse_order(params.order.as_deref())?;
    let commands = state
        .state
        .read(move |store| {
            store.query_commands(crate::state::CommandFilter {
                limit,
                since: params.since.as_deref(),
                until: params.until.as_deref(),
                status: params.status.as_deref(),
                terminal_id: params.terminal_id.as_deref(),
                after_id: params.after.as_deref(),
                order,
            })
        })
        .await?;
    let next_cursor = paging_cursor(&commands, limit);
    Ok(ApiSuccess::new(LogsCommandsResponse {
        commands: commands
            .into_iter()
            .map(|command| CommandLogJson {
                id: command.id,
                created_at: command.created_at,
                updated_at: command.updated_at,
                status: command.status,
                command: command.command,
                exit_status: command.exit_status,
            })
            .collect(),
        next_cursor,
    }))
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct LogsPermissionsParams {
    /// Values above 1000 are silently clamped to 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
    kind: Option<String>,
    source: Option<String>,
    since: Option<String>,
    until: Option<String>,
    after: Option<String>,
    permission_id: Option<String>,
    #[schemars(extend("enum" = ["asc", "desc", null]))]
    order: Option<String>,
}

pub(crate) async fn logs_permissions_handler(
    Query(params): Query<LogsPermissionsParams>,
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<LogsEventsResponse>, StackError> {
    let limit = params.limit.min(MAX_LOGS_LIMIT);
    let order = parse_order(params.order.as_deref())?;
    let events = state
        .state
        .read(move |store| {
            let (kind_exact, kind_prefix) = split_kind_filter(params.kind.as_deref());
            store.query_permission_events(EventFilter {
                limit,
                level: None,
                kind: kind_exact,
                kind_prefix,
                source: params.source.as_deref(),
                session_id: None,
                command_id: None,
                permission_id: params.permission_id.as_deref(),
                security_category: None,
                since: params.since.as_deref(),
                until: params.until.as_deref(),
                after_id: params.after.as_deref(),
                order,
            })
        })
        .await?;
    let next_cursor = paging_cursor(&events, limit);
    let events = events.into_iter().map(LogEventJson::from).collect();
    Ok(ApiSuccess::new(LogsEventsResponse {
        events,
        next_cursor,
    }))
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct LogsSecurityResponse {
    auth_failures: Vec<AuthFailureJson>,
    events: Vec<LogEventJson>,
    auth_failures_next_cursor: Option<String>,
    events_next_cursor: Option<String>,
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(default)]
pub(crate) struct LogsSecurityParams {
    /// Values above 1000 are silently clamped to 1000, not rejected.
    #[serde(default = "default_logs_limit")]
    limit: u32,
    since: Option<String>,
    until: Option<String>,
    after: Option<String>,
    auth_failures_after: Option<String>,
    events_after: Option<String>,
    #[schemars(extend("enum" = ["rate_limit", "origin_cors", "ip_block", "oversized_request", null]))]
    category: Option<String>,
    #[schemars(extend("enum" = ["asc", "desc", null]))]
    order: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AuthFailureJson {
    id: String,
    created_at: String,
    #[schemars(extend("enum" = ["session", "admin", "local", "unknown"]))]
    key_kind: String,
    #[schemars(extend("enum" = ["missing", "invalid", "wrong_kind", "malformed_header"]))]
    reason: String,
    client_ip: Option<String>,
    route: Option<String>,
    payload_json: String,
}

/// `GET /v1/logs/security` returns both `auth_failures` rows (durable record
/// of every rejected authentication) and `events` rows whose `kind` starts
/// with `security.*` (rate-limit hits, IP blocks, denied origins, oversized
/// requests, etc.). Two independent streams keep their existing schemas;
/// clients merge them on `created_at` for a unified timeline.
///
/// `category=` filters only the events stream (the rate_limit / origin_cors /
/// ip_block / oversized_request buckets are properties of the events table
/// only; auth_failures has its own reason taxonomy via its dedicated columns).
pub(crate) async fn logs_security_handler(
    Query(params): Query<LogsSecurityParams>,
    State(state): State<AppState>,
) -> std::result::Result<ApiSuccess<LogsSecurityResponse>, StackError> {
    let limit = params.limit.min(MAX_LOGS_LIMIT);
    let order = parse_order(params.order.as_deref())?;
    let security_category = parse_security_category(params.category.as_deref())?;
    let (auth_failures, security_events) = state
        .state
        .read(move |store| {
            let auth_failures_after = params
                .auth_failures_after
                .as_deref()
                .or(params.after.as_deref());
            let events_after = params.events_after.as_deref().or(params.after.as_deref());
            let auth_failures = store.query_auth_failures(AuthFailureFilter {
                limit,
                since: params.since.as_deref(),
                until: params.until.as_deref(),
                after_id: auth_failures_after,
                order,
            })?;
            let security_events = store.query_security_events(EventFilter {
                limit,
                since: params.since.as_deref(),
                until: params.until.as_deref(),
                after_id: events_after,
                security_category,
                order,
                ..EventFilter::default()
            })?;
            Ok((auth_failures, security_events))
        })
        .await?;
    let auth_failures_next_cursor = paging_cursor(&auth_failures, limit);
    let events_next_cursor = paging_cursor(&security_events, limit);
    Ok(ApiSuccess::new(LogsSecurityResponse {
        auth_failures: auth_failures
            .into_iter()
            .map(|failure| AuthFailureJson {
                id: failure.id,
                created_at: failure.created_at,
                key_kind: failure.key_kind,
                reason: failure.reason,
                client_ip: failure.client_ip,
                route: failure.route,
                payload_json: failure.payload_json,
            })
            .collect(),
        events: security_events
            .into_iter()
            .map(LogEventJson::from)
            .collect(),
        auth_failures_next_cursor,
        events_next_cursor,
    }))
}
