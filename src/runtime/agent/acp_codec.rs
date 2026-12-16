//! Free codec helpers translating between ACP protocol types and the daemon's
//! own request shapes, without needing an `AcpBridge` instance.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::RequestCancellation;
use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, IdleStateUpdate, IdleStopReason, MessageId, Meta,
    NewSessionResponse, PermissionOption, PermissionOptionId, PermissionOptionKind,
    ReadTextFileRequest, ReadTextFileResponse, RequestPermissionOutcome, RequestPermissionRequest,
    SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption, SessionConfigOptionValue,
    SessionId as AcpSessionId, SessionNotification, SessionUpdate, StateUpdate, SubagentUpdate,
    WriteTextFileRequest, WriteTextFileResponse,
};
use tokio::sync::{mpsc, oneshot};

use crate::config::AcpPromptAction;
use crate::error::{Result, StackError};
use crate::runtime::agent::acp_bridge::{
    AgentSessionConfigCategory, AgentSessionModeSelection, AgentSessionModelSelection,
};
use crate::runtime::agent::config_options::{SessionConfigOptionChoice, project_select_choices};
use crate::runtime::agent::session_sink::SessionEventSink;
use crate::runtime::mediation::permissions::{
    NewPermission, PermissionOutcome, PermissionService, PermissionSource,
};

/// Stable audit reason shared by the durable permission decision and its
/// published cancellation event when ACP `$/cancel_request` wins the race.
const ACP_REQUEST_CANCELLED_REASON: &str = "acp-request-cancelled";
/// Decision reason on the pending permissions of a subagent that reported its work cancelled.
const SUBAGENT_CANCELLED_PERMISSION_REASON: &str = "subagent-cancelled";
use crate::state::StateHandle;

use super::acp_bridge::{AcpPermissionPolicy, NotificationDrain, NotificationGuard};

/// `_meta` namespace for acp-stack's local protocol extensions.
const ACP_STACK_META_KEY: &str = "acpStack";
const MESSAGE_ID_META_KEY: &str = "messageId";
/// `_meta.acpStack` key naming the `prompts` row a durable user-prompt chunk
/// records, so a client can match the event against the id it got back from
/// `POST /v1/sessions/{id}/prompt`.
const PROMPT_ID_META_KEY: &str = "promptId";
/// `_meta.acpStack` key on a `session/prompt` response naming the session cursor
/// before that prompt.
const PROMPT_CURSOR_ID_META_KEY: &str = "promptCursorId";
/// `_meta.acpStack` key on a `session/fork` request carrying instructions for the forked session.
const FORK_INSTRUCTIONS_META_KEY: &str = "forkInstructions";
/// `_meta.acpStack` key on a `session/fork` request asking the adapter to trim the forked context.
const FORK_TRIM_META_KEY: &str = "forkTrim";
/// `_meta.acpStack` key on a head `session/fork` request naming the cursor whose prompt and
/// turn the fork keeps last.
const FORK_THROUGH_CURSOR_ID_META_KEY: &str = "forkThroughCursorId";

/// `_meta` namespace of the JetBrains AIR fork extension, the fork-point key the
/// vendor adapters (`claude-agent-acp`, `codex-acp`) read. `jetbrains` owns the
/// non-standard contract and `air` names the client that defined it.
const JETBRAINS_META_KEY: &str = "jetbrains";
const AIR_META_KEY: &str = "air";
const AIR_FORK_KEY: &str = "fork";
const AIR_FORK_VERSION_KEY: &str = "version";
/// The only version the vendor adapters accept; anything else makes them ignore
/// the fork point and fork the head instead.
const AIR_FORK_VERSION: u64 = 1;

/// At most one notification may wait behind the worker: each owns both parsed
/// ACP content and its raw JSON payload, so a deeper queue multiplies memory
/// use for large file diffs.
const SESSION_NOTIFICATION_BACKLOG: usize = 1;

/// Most updates held for one session whose local row does not exist yet.
const HELD_SESSION_UPDATES_PER_SESSION: usize = 256;

/// Most updates held across every session whose local row does not exist yet.
const HELD_SESSION_UPDATES_TOTAL: usize = 1024;

pub(super) struct QueuedSessionNotification {
    agent_session_id: String,
    update: SessionUpdate,
    payload: String,
    _guard: NotificationGuard,
}

/// One item on the session-notification worker's queue. Control items share
/// the notifications' FIFO, so holding and releasing are ordered against the
/// updates themselves without a lock.
pub(super) enum SessionQueueItem {
    Notification(Box<QueuedSessionNotification>),
    /// The agent answered `session/new` or `session/fork` with this id and its
    /// local row is not written yet. Sent before the dispatch loop releases
    /// the next message, so every later update for the id is held.
    Expect {
        agent_session_id: String,
    },
    /// The local row exists: write the held updates under it, then ack.
    Release {
        agent_session_id: String,
        local_session_id: String,
        ack: oneshot::Sender<()>,
    },
    /// The session will get no local row: discard what is held.
    Abandon {
        agent_session_id: String,
    },
    /// A `session/load` (`replay`) or `session/resume` of this root is about to be sent:
    /// its subagents' live state is withdrawn, and with `replay` their snapshots are
    /// history until the matching [`Self::AttachEnd`].
    AttachStart {
        agent_session_id: String,
        replay: bool,
    },
    /// The agent answered, or will not; a failed attach withdraws the live state again.
    AttachEnd {
        agent_session_id: String,
        replay: bool,
        succeeded: bool,
    },
}

pub(super) type SessionNotificationSender = mpsc::UnboundedSender<SessionQueueItem>;

/// A held update keeps no `NotificationGuard`, so it never counts as in
/// flight for the dispatch backlog, the drain barrier, or shutdown.
struct HeldSessionUpdate {
    update: SessionUpdate,
    payload: String,
}

#[derive(Default)]
struct HeldSession {
    updates: Vec<HeldSessionUpdate>,
    /// Updates discarded after this session overflowed; once nonzero,
    /// everything until release or abandon is discarded too.
    discarded: usize,
}

/// Updates for sessions whose local row does not exist yet, owned by the
/// notification worker.
#[derive(Default)]
struct HeldSessionUpdates {
    sessions: HashMap<String, HeldSession>,
    total: usize,
}

impl HeldSessionUpdates {
    fn expect(&mut self, agent_session_id: String) {
        self.sessions.entry(agent_session_id).or_default();
    }

    /// Hold `notification` when its session is expected; otherwise hand it
    /// back for the normal path.
    fn hold(
        &mut self,
        notification: Box<QueuedSessionNotification>,
    ) -> Option<Box<QueuedSessionNotification>> {
        let Some(session) = self.sessions.get_mut(&notification.agent_session_id) else {
            return Some(notification);
        };
        if session.discarded > 0 {
            session.discarded += 1;
            return None;
        }
        if session.updates.len() >= HELD_SESSION_UPDATES_PER_SESSION
            || self.total >= HELD_SESSION_UPDATES_TOTAL
        {
            self.total -= session.updates.len();
            session.discarded = session.updates.len() + 1;
            session.updates.clear();
            return None;
        }
        let QueuedSessionNotification {
            update, payload, ..
        } = *notification;
        session.updates.push(HeldSessionUpdate { update, payload });
        self.total += 1;
        None
    }

    fn take(&mut self, agent_session_id: &str) -> Option<HeldSession> {
        let session = self.sessions.remove(agent_session_id)?;
        self.total -= session.updates.len();
        Some(session)
    }

    fn discard(&mut self, agent_session_id: &str, reason: &'static str) {
        if let Some(session) = self.take(agent_session_id) {
            warn_discarded(
                agent_session_id,
                session.discarded + session.updates.len(),
                reason,
            );
        }
    }
}

fn warn_discarded(agent_session_id: &str, count: usize, reason: &'static str) {
    if count > 0 {
        tracing::warn!(
            agent_session_id,
            count,
            reason,
            "discarded ACP session updates held while the session was being opened"
        );
    }
}

/// Agent session ids, each with how many operations of one kind are in flight for it.
#[derive(Default)]
pub(super) struct SessionCounts(HashMap<String, usize>);

impl SessionCounts {
    pub(super) fn add(&mut self, agent_session_id: &str) {
        *self.0.entry(agent_session_id.to_owned()).or_default() += 1;
    }

    pub(super) fn remove(&mut self, agent_session_id: &str) {
        if let Some(count) = self.0.get_mut(agent_session_id) {
            *count -= 1;
            if *count == 0 {
                self.0.remove(agent_session_id);
            }
        }
    }

    pub(super) fn contains(&self, agent_session_id: &str) -> bool {
        self.0.contains_key(agent_session_id)
    }

    fn agent_session_ids(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
}

/// `replaying` holds the roots whose `session/load` is replaying history.
async fn record_session_update(
    sink: &Arc<dyn SessionEventSink>,
    permissions: &AcpPermissionPolicy,
    replaying: &SessionCounts,
    agent_session_id: &str,
    update: &SessionUpdate,
    payload: &str,
) {
    if let SessionUpdate::SubagentUpdate(subagent) = update {
        let replaying = replaying.agent_session_ids();
        let child_session_id = sink
            .record_subagent_update(agent_session_id, subagent, payload, &replaying)
            .await;
        // The agent stopped this child's work, so its open requests no longer apply; ACP
        // has the client settle them as if it had cancelled the child itself.
        if let Some(child_session_id) = child_session_id
            && reports_cancelled(subagent)
            && let AcpPermissionPolicy::Service(service) = permissions
            && let Err(error) = service
                .cancel_pending_for_session(&child_session_id, SUBAGENT_CANCELLED_PERMISSION_REASON)
                .await
        {
            tracing::warn!(
                error = %crate::error::report(&error),
                session_id = %child_session_id,
                "failed to cancel the pending permissions of a cancelled ACP subagent"
            );
        }
        return;
    }
    if sink.capture_session_update(agent_session_id, update).await {
        sink.append_session_update(
            agent_session_id,
            update,
            payload,
            &replaying.agent_session_ids(),
        )
        .await;
    }
}

fn reports_cancelled(update: &SubagentUpdate) -> bool {
    matches!(
        &update.state,
        MaybeUndefined::Value(StateUpdate::Idle(IdleStateUpdate {
            stop_reason: Some(IdleStopReason::Cancelled),
            ..
        }))
    )
}

/// The span of a root's `session/load` or `session/resume`, in the notification queue's
/// order: opened before the request is sent and closed by the request's ordered answer
/// callback, before any later message is dispatched. ACP makes the attach drop what the
/// client knew live about the root's subagents, and makes a load's answer the boundary
/// between replayed subagent snapshots and current ones.
pub(super) struct AttachWindow {
    queue: SessionNotificationSender,
    agent_session_id: String,
    replay: bool,
    succeeded: bool,
}

impl AttachWindow {
    pub(super) fn open(
        queue: SessionNotificationSender,
        agent_session_id: String,
        replay: bool,
    ) -> Self {
        let start = SessionQueueItem::AttachStart {
            agent_session_id: agent_session_id.clone(),
            replay,
        };
        if queue.send(start).is_err() {
            tracing::debug!(
                agent_session_id,
                "session/update worker already stopped; no attach to track"
            );
        }
        Self {
            queue,
            agent_session_id,
            replay,
            succeeded: false,
        }
    }

    /// Close the window on the agent's answer. A window dropped unanswered counts as failed.
    pub(super) fn close(mut self, succeeded: bool) {
        self.succeeded = succeeded;
    }
}

impl Drop for AttachWindow {
    fn drop(&mut self) {
        let end = SessionQueueItem::AttachEnd {
            agent_session_id: std::mem::take(&mut self.agent_session_id),
            replay: self.replay,
            succeeded: self.succeeded,
        };
        if self.queue.send(end).is_err() {
            tracing::debug!("session/update worker already stopped; no attach to close");
        }
    }
}

/// Updates held for a session the agent opened through `session/new` or
/// `session/fork`, until its local row exists. Dropping the claim without
/// [`Self::release`] discards them, so every failed or abandoned open lets go.
#[derive(Debug)]
pub struct PendingSessionUpdates {
    held: Option<(SessionNotificationSender, String)>,
}

impl PendingSessionUpdates {
    pub(super) fn held(queue: SessionNotificationSender, agent_session_id: String) -> Self {
        Self {
            held: Some((queue, agent_session_id)),
        }
    }

    /// A claim for a sink that resolves no local rows, so nothing is held.
    pub(super) fn inert() -> Self {
        Self { held: None }
    }

    /// Write the held updates under `local_session_id`. Returns once they are
    /// queued in the sink, ahead of any update received after them.
    pub async fn release(mut self, local_session_id: &str) {
        let Some((queue, agent_session_id)) = self.held.take() else {
            return;
        };
        let (ack, acked) = oneshot::channel();
        let release = SessionQueueItem::Release {
            agent_session_id: agent_session_id.clone(),
            local_session_id: local_session_id.to_owned(),
            ack,
        };
        if queue.send(release).is_err() {
            tracing::warn!(
                agent_session_id,
                "session/update worker stopped; held updates were not released"
            );
            return;
        }
        if acked.await.is_err() {
            tracing::warn!(
                agent_session_id,
                "session/update worker stopped before releasing held updates"
            );
        }
    }
}

impl Drop for PendingSessionUpdates {
    fn drop(&mut self) {
        if let Some((queue, agent_session_id)) = self.held.take()
            && queue
                .send(SessionQueueItem::Abandon { agent_session_id })
                .is_err()
        {
            tracing::debug!("session/update worker already stopped; nothing held to abandon");
        }
    }
}

pub(super) fn spawn_session_notification_queue(
    sink: Arc<dyn SessionEventSink>,
    permissions: AcpPermissionPolicy,
) -> SessionNotificationSender {
    let (sender, mut receiver) = mpsc::unbounded_channel::<SessionQueueItem>();
    let worker = tokio::spawn(async move {
        let mut held = HeldSessionUpdates::default();
        let mut replaying = SessionCounts::default();
        while let Some(item) = receiver.recv().await {
            match item {
                SessionQueueItem::Notification(notification) => {
                    if let Some(notification) = held.hold(notification) {
                        record_session_update(
                            &sink,
                            &permissions,
                            &replaying,
                            &notification.agent_session_id,
                            &notification.update,
                            &notification.payload,
                        )
                        .await;
                    }
                }
                SessionQueueItem::Expect { agent_session_id } => held.expect(agent_session_id),
                SessionQueueItem::Release {
                    agent_session_id,
                    local_session_id,
                    ack,
                } => {
                    if let Some(session) = held.take(&agent_session_id) {
                        sink.remember_local_session(&agent_session_id, &local_session_id)
                            .await;
                        warn_discarded(&agent_session_id, session.discarded, "overflow");
                        for update in session.updates {
                            record_session_update(
                                &sink,
                                &permissions,
                                &replaying,
                                &agent_session_id,
                                &update.update,
                                &update.payload,
                            )
                            .await;
                        }
                    }
                    if ack.send(()).is_err() {
                        tracing::debug!(
                            agent_session_id,
                            "held-update release waiter gave up before the ack"
                        );
                    }
                }
                SessionQueueItem::Abandon { agent_session_id } => {
                    held.discard(&agent_session_id, "abandoned");
                }
                SessionQueueItem::AttachStart {
                    agent_session_id,
                    replay,
                } => {
                    sink.withdraw_subagent_state(&agent_session_id).await;
                    if replay {
                        replaying.add(&agent_session_id);
                    }
                }
                SessionQueueItem::AttachEnd {
                    agent_session_id,
                    replay,
                    succeeded,
                } => {
                    if replay {
                        replaying.remove(&agent_session_id);
                    }
                    if !succeeded {
                        sink.withdraw_subagent_state(&agent_session_id).await;
                    }
                }
            }
        }
        for (agent_session_id, session) in held.sessions {
            warn_discarded(
                &agent_session_id,
                session.discarded + session.updates.len(),
                "worker stopped",
            );
        }
    });
    tokio::spawn(async move {
        if let Err(error) = worker.await {
            tracing::error!(
                error = %crate::error::report(&error),
                "session/update worker panicked; this agent's later notifications are dropped",
            );
        }
    });
    sender
}

/// Fork-point `_meta` for adapters that honor the JetBrains AIR extension. The
/// id is one the adapter itself emitted as a `session/update` `messageId`, not
/// an acp-stack prompt message id, because that is what the adapter resolves
/// against its own transcript.
pub fn air_fork_point_meta(message_id: &str) -> Meta {
    let mut fork = serde_json::Map::new();
    fork.insert(
        AIR_FORK_VERSION_KEY.to_owned(),
        serde_json::Value::from(AIR_FORK_VERSION),
    );
    fork.insert(
        MESSAGE_ID_META_KEY.to_owned(),
        serde_json::Value::String(message_id.to_owned()),
    );
    let mut air = serde_json::Map::new();
    air.insert(AIR_FORK_KEY.to_owned(), serde_json::Value::Object(fork));
    let mut jetbrains = serde_json::Map::new();
    jetbrains.insert(AIR_META_KEY.to_owned(), serde_json::Value::Object(air));
    let mut meta = Meta::new();
    meta.insert(
        JETBRAINS_META_KEY.to_owned(),
        serde_json::Value::Object(jetbrains),
    );
    meta
}

/// The acp-stack extensions a `session/fork` request carries in `_meta.acpStack`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForkExtensions<'a> {
    /// Instructions for the forked session.
    pub instructions: Option<&'a str>,
    /// Whether the adapter trims the forked context its agent receives.
    pub trim: bool,
}

/// The whole `_meta` of a `session/fork` request: the AIR fork point, the cursor a head
/// fork keeps through, and the acp-stack extensions side by side, `None` when it carries none.
pub fn fork_request_meta(
    air_message_id: Option<&str>,
    through_cursor_id: Option<&str>,
    extensions: ForkExtensions<'_>,
) -> Option<Meta> {
    let mut meta = air_message_id.map(air_fork_point_meta).unwrap_or_default();
    let mut acp_stack = serde_json::Map::new();
    if let Some(cursor_id) = through_cursor_id {
        acp_stack.insert(
            FORK_THROUGH_CURSOR_ID_META_KEY.to_owned(),
            serde_json::Value::String(cursor_id.to_owned()),
        );
    }
    if let Some(instructions) = extensions.instructions {
        acp_stack.insert(
            FORK_INSTRUCTIONS_META_KEY.to_owned(),
            serde_json::Value::String(instructions.to_owned()),
        );
    }
    if extensions.trim {
        acp_stack.insert(FORK_TRIM_META_KEY.to_owned(), serde_json::Value::Bool(true));
    }
    if !acp_stack.is_empty() {
        meta.insert(
            ACP_STACK_META_KEY.to_owned(),
            serde_json::Value::Object(acp_stack),
        );
    }
    (!meta.is_empty()).then_some(meta)
}

/// Read back an AIR fork point, for tests.
pub fn air_fork_point_message_id(meta: Option<&Meta>) -> Option<&str> {
    let fork = meta?
        .get(JETBRAINS_META_KEY)?
        .get(AIR_META_KEY)?
        .get(AIR_FORK_KEY)?;
    if fork.get(AIR_FORK_VERSION_KEY)?.as_u64()? != AIR_FORK_VERSION {
        return None;
    }
    fork.get(MESSAGE_ID_META_KEY)?.as_str()
}

/// The session cursor id an agent returned on its `session/prompt` response.
pub fn prompt_response_cursor_id(meta: Option<&Meta>) -> Option<&str> {
    meta?
        .get(ACP_STACK_META_KEY)?
        .get(PROMPT_CURSOR_ID_META_KEY)?
        .as_str()
        .filter(|cursor_id| !cursor_id.is_empty())
}

/// Serialize one accepted prompt content block as an ACP `session/update`
/// notification carrying a `user_message_chunk`. This is the shape the daemon
/// persists for the user's own turn, so a transcript rebuilt from the event log
/// holds both sides of the conversation rather than agent output alone.
///
/// The chunk's `messageId` is the prompt's message id, and `_meta.acpStack.promptId`
/// names the prompt row.
pub fn user_prompt_chunk_payload(
    agent_session_id: &str,
    message_id: &str,
    prompt_id: &str,
    content: ContentBlock,
) -> Result<String> {
    let mut stack = serde_json::Map::new();
    stack.insert(
        PROMPT_ID_META_KEY.to_owned(),
        serde_json::Value::String(prompt_id.to_owned()),
    );
    let mut meta = Meta::new();
    meta.insert(
        ACP_STACK_META_KEY.to_owned(),
        serde_json::Value::Object(stack),
    );
    let chunk = ContentChunk::new(content)
        .message_id(MessageId::new(message_id))
        .meta(meta);
    let notification = SessionNotification::new(
        AcpSessionId::new(agent_session_id),
        SessionUpdate::UserMessageChunk(chunk),
    );
    serde_json::to_string(&notification).map_err(|err| StackError::StateInvalidJson {
        field: "session.update",
        reason: err.to_string(),
    })
}

pub fn session_config_id_for_value(
    config_options: Option<&[SessionConfigOption]>,
    category: AgentSessionConfigCategory,
    value: &str,
) -> Result<String> {
    let Some(config_options) = config_options else {
        return Err(StackError::AgentConfigProvision {
            path: PathBuf::from("ACP session config options"),
            reason: format!(
                "agent did not advertise a `{}` session config option",
                category.id()
            ),
        });
    };
    for option in config_options {
        // An agent may ship a boolean option under a typed-lane category or id
        // (e.g. a "thinking" toggle). The typed lanes only speak select values,
        // so a non-select match must not shadow a later select.
        if !matches!(option.kind, SessionConfigKind::Select(_)) {
            continue;
        }
        let category_matches = option
            .category
            .as_ref()
            .is_some_and(|option_category| category.matches(option_category));
        let id_matches = category.matches_id(option.id.0.as_ref());
        if (category_matches || id_matches) && session_config_option_contains_value(option, value) {
            return Ok(option.id.0.to_string());
        }
    }
    Err(StackError::AgentConfigProvision {
        path: PathBuf::from("ACP session config options"),
        reason: format!(
            "agent did not advertise `{value}` as an available `{}`",
            category.id()
        ),
    })
}

/// Locate the advertised select option for `category`: select-only, matched by
/// the ACP category verbatim or by the option id. The id-only match is the
/// legacy behavior `advertised_values_for_category` relies on, so both the value
/// and choice projections share one matcher and cannot drift.
fn find_config_option(
    config_options: Option<&[SessionConfigOption]>,
    category: AgentSessionConfigCategory,
) -> Result<&SessionConfigOption> {
    let Some(config_options) = config_options else {
        return Err(missing_config_option(category));
    };
    for option in config_options {
        // Same select-only guard as `session_config_id_for_value`.
        if !matches!(option.kind, SessionConfigKind::Select(_)) {
            continue;
        }
        let category_matches = option
            .category
            .as_ref()
            .is_some_and(|option_category| category.matches(option_category));
        let id_matches = category.matches_id(option.id.0.as_ref());
        if category_matches || id_matches {
            return Ok(option);
        }
    }
    Err(missing_config_option(category))
}

fn missing_config_option(category: AgentSessionConfigCategory) -> StackError {
    StackError::AgentConfigProvision {
        path: PathBuf::from("ACP session config options"),
        reason: format!(
            "agent did not advertise a `{}` session config option",
            category.id()
        ),
    }
}

pub fn session_config_values(
    config_options: Option<&[SessionConfigOption]>,
    category: AgentSessionConfigCategory,
) -> Result<Vec<String>> {
    let mut values = session_config_option_values(find_config_option(config_options, category)?);
    values.sort();
    values.dedup();
    Ok(values)
}

pub fn session_model_selection_for_value(
    response: &NewSessionResponse,
    value: &str,
) -> Result<AgentSessionModelSelection> {
    if let Some(config_options) = response.config_options.as_deref()
        && let Ok(config_id) = session_config_id_for_value(
            Some(config_options),
            AgentSessionConfigCategory::Model,
            value,
        )
    {
        return Ok(AgentSessionModelSelection::ConfigOption { config_id });
    }
    Err(StackError::AgentConfigProvision {
        path: PathBuf::from("ACP session config options"),
        reason: format!("agent did not advertise `{value}` as an available `model`"),
    })
}

pub fn session_model_values(response: &NewSessionResponse) -> Result<Vec<String>> {
    session_config_values(
        response.config_options.as_deref(),
        AgentSessionConfigCategory::Model,
    )
}

/// Advertised model choices in the agent's presentation order, deduped by value
/// keeping the first occurrence. Unlike [`session_model_values`] the order is
/// preserved and the ACP select `name` and group are carried, so a client can
/// present models as the agent offered them with the agent's own labels.
pub fn session_model_choices(
    response: &NewSessionResponse,
) -> Result<Vec<SessionConfigOptionChoice>> {
    let option = find_config_option(
        response.config_options.as_deref(),
        AgentSessionConfigCategory::Model,
    )?;
    let mut seen = std::collections::HashSet::new();
    Ok(session_config_option_choices(option)
        .into_iter()
        .filter(|choice| seen.insert(choice.value.clone()))
        .collect())
}

/// Resolve a mode `value` to how it must be applied. `config_options` is
/// authoritative; the native `modes` field is consulted only when no mode
/// config option is advertised, so an agent shipping both keeps config_options
/// behavior unchanged.
pub fn session_mode_selection_for_value(
    response: &NewSessionResponse,
    value: &str,
) -> Result<AgentSessionModeSelection> {
    // config_options is authoritative: when a mode config option is advertised,
    // resolve strictly against it (native modes are ignored), matching
    // `session_mode_values`. An unlisted value is then a softenable miss, not a
    // silent jump to the native lane.
    if session_config_values(
        response.config_options.as_deref(),
        AgentSessionConfigCategory::Mode,
    )
    .is_ok()
    {
        let config_id = session_config_id_for_value(
            response.config_options.as_deref(),
            AgentSessionConfigCategory::Mode,
            value,
        )?;
        return Ok(AgentSessionModeSelection::ConfigOption { config_id });
    }
    if let Some(modes) = response.modes.as_ref()
        && modes
            .available_modes
            .iter()
            .any(|mode| mode.id.0.as_ref() == value)
    {
        return Ok(AgentSessionModeSelection::NativeMode {
            mode_id: value.to_owned(),
        });
    }
    Err(StackError::AgentConfigProvision {
        path: PathBuf::from("ACP session config options"),
        reason: format!("agent did not advertise `{value}` as an available `mode`"),
    })
}

/// Advertised mode ids: the `config_options` mode values when present, else the
/// native `modes` field's available mode ids.
pub fn session_mode_values(response: &NewSessionResponse) -> Result<Vec<String>> {
    if let Ok(values) = session_config_values(
        response.config_options.as_deref(),
        AgentSessionConfigCategory::Mode,
    ) {
        return Ok(values);
    }
    if let Some(modes) = response.modes.as_ref() {
        let mut values: Vec<String> = modes
            .available_modes
            .iter()
            .map(|mode| mode.id.0.to_string())
            .collect();
        values.sort();
        values.dedup();
        return Ok(values);
    }
    // No config option and no native modes: reuse the canonical "did not
    // advertise a `mode` option" error.
    session_config_values(
        response.config_options.as_deref(),
        AgentSessionConfigCategory::Mode,
    )
}

/// One typed lane as the agent offers it, for a client presenting it as a picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvertisedSelect {
    /// The agent's own order, deduped keeping the first occurrence.
    pub values: Vec<String>,
    /// The value the session holds.
    pub current: String,
}

/// The advertised lane for `category`. Unlike [`session_config_values`] the agent's order is
/// kept and the current value carried; mode falls back to the native `modes` field like
/// [`session_mode_values`].
pub fn session_advertised_select(
    response: &NewSessionResponse,
    category: AgentSessionConfigCategory,
) -> Result<AdvertisedSelect> {
    let option = match find_config_option(response.config_options.as_deref(), category) {
        Ok(option) => option,
        Err(error) => {
            return match (category, response.modes.as_ref()) {
                (AgentSessionConfigCategory::Mode, Some(modes)) => Ok(AdvertisedSelect {
                    values: first_occurrences(
                        modes
                            .available_modes
                            .iter()
                            .map(|mode| mode.id.0.to_string()),
                    ),
                    current: modes.current_mode_id.0.to_string(),
                }),
                _ => Err(error),
            };
        }
    };
    let SessionConfigKind::Select(select) = &option.kind else {
        return Err(missing_config_option(category));
    };
    Ok(AdvertisedSelect {
        values: first_occurrences(session_config_option_values(option)),
        current: select.current_value.0.to_string(),
    })
}

fn first_occurrences(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

pub(crate) fn session_config_option_contains_value(
    option: &SessionConfigOption,
    value: &str,
) -> bool {
    session_config_option_values(option)
        .iter()
        .any(|candidate| candidate == value)
}

/// Whether the advertised option `config_id` already reports `value` as its current value, so
/// a `session/set_config_option` for it would be a round trip that changes nothing.
pub(crate) fn session_config_option_is_current(
    config_options: Option<&[SessionConfigOption]>,
    config_id: &str,
    value: &SessionConfigOptionValue,
) -> bool {
    let Some(option) = config_options
        .unwrap_or_default()
        .iter()
        .find(|option| option.id.0.as_ref() == config_id)
    else {
        return false;
    };
    match (&option.kind, value) {
        (SessionConfigKind::Select(select), SessionConfigOptionValue::ValueId { value }) => {
            select.current_value.0.as_ref() == value.0.as_ref()
        }
        (SessionConfigKind::Boolean(boolean), SessionConfigOptionValue::Boolean { value }) => {
            boolean.current_value == *value
        }
        _ => false,
    }
}

fn session_config_option_values(option: &SessionConfigOption) -> Vec<String> {
    session_config_option_choices(option)
        .into_iter()
        .map(|choice| choice.value)
        .collect()
}

/// Select choices in advertised order, each grouped one carrying its group, through the
/// snapshot's own projection so the two lanes never disagree on the choice set.
fn session_config_option_choices(option: &SessionConfigOption) -> Vec<SessionConfigOptionChoice> {
    match &option.kind {
        SessionConfigKind::Select(select) => {
            project_select_choices(&select.options).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// Forward a `session/request_permission` through the durable
/// PermissionService and translate the decision back to an ACP
/// `RequestPermissionOutcome`. ACP request cancellation atomically settles the
/// durable permission BEFORE returning JSON-RPC `-32800`.
pub(crate) async fn resolve_acp_permission(
    service: &PermissionService,
    sink: &Arc<dyn SessionEventSink>,
    request: RequestPermissionRequest,
    cancellation: Option<RequestCancellation>,
) -> std::result::Result<RequestPermissionOutcome, agent_client_protocol::Error> {
    let detail = match serde_json::to_value(&request) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(error = %crate::error::report(&err), "failed to serialize permission request");
            return Err(agent_client_protocol::Error::internal_error());
        }
    };
    let agent_session_id = request.session_id.0.to_string();
    let Some(session_id) = sink.local_session_id(&agent_session_id).await else {
        return Ok(RequestPermissionOutcome::Cancelled);
    };
    let first_option_id = request
        .options
        .first()
        .map(|opt| opt.option_id.0.to_string());

    // Policy answers the request as it arrives. An agent that offered no option
    // that grants leaves an approval no id to name, so the request is cancelled at once.
    if service.acp_prompt_action() == AcpPromptAction::Approve {
        let Some(option) = allow_kind_option(&request) else {
            tracing::info!(
                session_id = %session_id,
                "cancelled an agent permission request that offered no option to grant"
            );
            return Ok(RequestPermissionOutcome::Cancelled);
        };
        let option_id = option.option_id.0.to_string();
        return match service
            .approve_by_policy(NewPermission {
                source: PermissionSource::Acp,
                requester: Some(format!("session:{session_id}")),
                subject_id: Some(session_id),
                detail,
            })
            .await
        {
            Ok(_) => Ok(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(PermissionOptionId::new(option_id)),
            )),
            Err(err) => {
                tracing::warn!(error = %crate::error::report(&err), "permission service rejected a policy approval");
                Err(agent_client_protocol::Error::internal_error())
            }
        };
    }

    let (record, mut rx) = match service
        .request(NewPermission {
            source: PermissionSource::Acp,
            requester: Some(format!("session:{session_id}")),
            subject_id: Some(session_id),
            detail,
        })
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(error = %crate::error::report(&err), "permission service rejected ACP passthrough");
            return Err(agent_client_protocol::Error::internal_error());
        }
    };

    let outcome = tokio::select! {
        outcome = &mut rx => outcome,
        () = wait_for_request_cancellation(cancellation) => {
            match service
                .cancel_if_pending(&record.id, ACP_REQUEST_CANCELLED_REASON)
                .await
            {
                Ok(true) => return Err(agent_client_protocol::Error::request_cancelled()),
                Ok(false) => rx.await,
                Err(error) => {
                    tracing::warn!(error = %crate::error::report(&error), permission_id = %record.id, "failed to persist ACP permission cancellation");
                    return Err(agent_client_protocol::Error::internal_error());
                }
            }
        }
    };

    match outcome {
        Ok(PermissionOutcome::Approved { option_id, .. }) => {
            let chosen = option_id.or(first_option_id);
            Ok(match chosen {
                Some(id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    PermissionOptionId::new(id),
                )),
                None => RequestPermissionOutcome::Cancelled,
            })
        }
        Ok(_) => Ok(RequestPermissionOutcome::Cancelled),
        Err(error) => {
            tracing::warn!(error = %crate::error::report(&error), permission_id = %record.id, "ACP permission waiter closed before a decision");
            Err(agent_client_protocol::Error::internal_error())
        }
    }
}

async fn wait_for_request_cancellation(cancellation: Option<RequestCancellation>) {
    match cancellation {
        Some(cancellation) => cancellation.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Approve without an operator: first `AllowOnce`, else first `AllowAlways`.
/// One-shot grants come first so a testflight prompt never leaves a durable
/// allow behind in harness-side state; reject-kind options are never selected.
pub(crate) fn auto_approve_acp_permission(
    request: &RequestPermissionRequest,
) -> RequestPermissionOutcome {
    match allow_kind_option(request) {
        Some(option) => {
            tracing::info!(
                option = %option.name,
                "auto-approved agent permission request"
            );
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option.option_id.clone(),
            ))
        }
        None => RequestPermissionOutcome::Cancelled,
    }
}

/// The option to select when a grant is answered without an operator: first
/// `AllowOnce`, else first `AllowAlways`. One-shot grants come first so a grant
/// never leaves a durable allow behind on the agent side; reject-kind options
/// are never selected, and an agent that offered no grant gets `None`.
fn allow_kind_option(request: &RequestPermissionRequest) -> Option<&PermissionOption> {
    request
        .options
        .iter()
        .find(|option| option.kind == PermissionOptionKind::AllowOnce)
        .or_else(|| {
            request
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::AllowAlways)
        })
}

/// Byte cap on `fs/read_text_file`; ACP has no size field on the request.
const ACP_FS_READ_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Everything the `fs/*` handlers need.
pub(crate) struct AcpFsContext {
    /// Opened on the agent cwd once at bridge spawn, so swapping that path for
    /// a symlink later cannot redirect fs requests.
    pub(crate) anchor: Arc<crate::workload_fs::Anchor>,
    /// The cwd as the bridge was given it; agents may echo this spelling back
    /// instead of the anchor's canonical one.
    pub(crate) cwd: PathBuf,
    /// Reads and writes run with the workload identity's credentials when one
    /// is declared.
    pub(crate) sandbox: crate::runtime::sandbox::SandboxProfile,
    /// `None` (e.g. discovery probes) means writes leave no `fs.write` audit
    /// event behind.
    pub(crate) state: Option<StateHandle>,
    pub(crate) sink: Arc<dyn SessionEventSink>,
}

impl AcpFsContext {
    fn relative_path(
        &self,
        requested: &Path,
        intent: crate::workspace::PathIntent,
    ) -> std::result::Result<PathBuf, AcpFsError> {
        crate::workspace::anchored_relative_path(&self.anchor, &self.cwd, requested, intent)
            .map_err(acp_fs_error)
    }
}

/// `fs/read_text_file`: workspace-contained disk read with optional 1-based
/// `line` offset and `limit` line count.
pub(crate) async fn handle_read_text_file(
    context: &AcpFsContext,
    request: ReadTextFileRequest,
) -> std::result::Result<ReadTextFileResponse, AcpFsError> {
    let agent_session_id = request.session_id.0.to_string();
    if context
        .sink
        .local_session_id(&agent_session_id)
        .await
        .is_none()
    {
        return Err(unknown_session_error(&agent_session_id));
    }
    let relative =
        context.relative_path(&request.path, crate::workspace::PathIntent::ReadExisting)?;
    let anchor = Arc::clone(&context.anchor);
    let requested = request.path.to_string_lossy().into_owned();
    let read = context
        .sandbox
        .executor()
        .run_async(crate::workload_fs::DEFAULT_JOB_TIMEOUT, move || {
            crate::workspace::read_file(&anchor, &relative, &requested, ACP_FS_READ_MAX_BYTES)
        })
        .await
        .map_err(acp_fs_error)?;
    let content = String::from_utf8(read.content).map_err(|_| {
        AcpFsError::invalid_params().data(serde_json::json!({
            "reason": "file is not valid UTF-8 text",
        }))
    })?;
    Ok(ReadTextFileResponse::new(slice_lines(
        &content,
        request.line,
        request.limit,
    )))
}

/// `fs/write_text_file`: workspace-contained atomic write-through plus a
/// durable `fs.write` audit event when state is attached.
pub(crate) async fn handle_write_text_file(
    context: &AcpFsContext,
    request: WriteTextFileRequest,
) -> std::result::Result<WriteTextFileResponse, AcpFsError> {
    let agent_session_id = request.session_id.0.to_string();
    let Some(local_session_id) = context.sink.local_session_id(&agent_session_id).await else {
        return Err(unknown_session_error(&agent_session_id));
    };
    let relative =
        context.relative_path(&request.path, crate::workspace::PathIntent::WriteOrCreate)?;
    let path = context.anchor.path().join(&relative);
    let anchor = Arc::clone(&context.anchor);
    let requested = request.path.to_string_lossy().into_owned();
    let options = crate::workspace::workload_write_options(&context.sandbox);
    let content = request.content;
    let metadata = context
        .sandbox
        .executor()
        .run_async(crate::workload_fs::DEFAULT_JOB_TIMEOUT, move || {
            crate::workspace::write_file(
                &anchor,
                &relative,
                &requested,
                content.as_bytes(),
                &options,
            )
        })
        .await
        .map_err(acp_fs_error)?;
    if let Some(state) = &context.state {
        let payload = serde_json::json!({
            "session_id": local_session_id,
            "path": path.to_string_lossy(),
            "bytes": metadata.size,
        })
        .to_string();
        let recorded = state
            .write(move |store| {
                store.append_event_with_source(
                    "info",
                    "fs.write",
                    crate::state::EVENT_SOURCE_ACP,
                    "",
                    &payload,
                )
            })
            .await;
        if let Err(error) = recorded {
            tracing::warn!(error = %crate::error::report(&error), "failed to record fs.write audit event");
        }
    }
    Ok(WriteTextFileResponse::new())
}

type AcpFsError = agent_client_protocol::Error;

fn unknown_session_error(agent_session_id: &str) -> AcpFsError {
    AcpFsError::invalid_params().data(serde_json::json!({
        "reason": format!("unknown session `{agent_session_id}`"),
    }))
}

/// Map workspace errors onto the ACP error space.
fn acp_fs_error(error: StackError) -> AcpFsError {
    match &error {
        StackError::WorkspaceNotFound { .. } => {
            agent_client_protocol::v1::schema::Error::resource_not_found(None).into()
        }
        StackError::WorkspacePathInvalid { .. }
        | StackError::WorkspaceSymlinkEscape { .. }
        | StackError::WorkspaceParentNotFound { .. }
        | StackError::WorkspacePermissionDenied { .. }
        | StackError::WorkspaceTooLarge { .. } => {
            AcpFsError::invalid_params().data(serde_json::json!({
                "reason": error.to_string(),
            }))
        }
        _ => AcpFsError::into_internal_error(error),
    }
}

/// Apply ACP's optional 1-based `line` offset and `limit` line count.
fn slice_lines(content: &str, line: Option<u32>, limit: Option<u32>) -> String {
    if line.is_none() && limit.is_none() {
        return content.to_owned();
    }
    let start = line.map_or(0, |line| line.saturating_sub(1) as usize);
    let selected: Vec<&str> = match limit {
        Some(limit) => content.lines().skip(start).take(limit as usize).collect(),
        None => content.lines().skip(start).collect(),
    };
    selected.join("\n")
}

pub(super) async fn enqueue_session_notification(
    sender: &SessionNotificationSender,
    drain: Arc<NotificationDrain>,
    note: SessionNotification,
) {
    let payload = match serde_json::to_string(&note) {
        Ok(payload) => payload,
        Err(err) => {
            tracing::warn!(error = %crate::error::report(&err), "failed to serialize session/update; dropping");
            return;
        }
    };
    let agent_session_id = note.session_id.0.to_string();
    let announces_subagent = matches!(note.update, SessionUpdate::SubagentUpdate(_));
    let notification = QueuedSessionNotification {
        agent_session_id,
        update: note.update,
        payload,
        _guard: drain.enter(),
    };
    if sender
        .send(SessionQueueItem::Notification(Box::new(notification)))
        .is_err()
    {
        tracing::warn!("session/update worker stopped; dropping notification");
        return;
    }
    // Ownership must transfer to the drain-owned worker BEFORE this await, or
    // a notification in flight is lost at shutdown.
    if announces_subagent {
        // The child's first request may be the next message, and it must find the
        // child's row, so nothing is dispatched until this update is recorded.
        drain.wait_idle().await;
    } else {
        drain.wait_at_most(SESSION_NOTIFICATION_BACKLOG).await;
    }
}

#[cfg(test)]
mod tests;
