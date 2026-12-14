use super::*;
use crate::config::PermissionTimeoutAction;
use crate::events::EventHub;
use crate::runtime::agent::session_changes::SessionChangesHandle;
use crate::runtime::mediation::permissions::PermissionService;
use crate::state::StateStore;
use agent_client_protocol::JsonRpcMessage;
use agent_client_protocol::v1::schema::{
    AgentNotification, PermissionOption, PermissionOptionId, PermissionOptionKind,
    RequestPermissionRequest, SessionId, SessionUpdate, ToolCallId, ToolCallUpdate,
    ToolCallUpdateFields,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// `create_session` softens exactly the `AgentConfigProvision` variant from
// these lookups into an ignored-feature record; any other variant would become
// a session-creation hard failure.
#[test]
fn mode_lookup_only_constructs_agent_config_provision() {
    let missing = session_config_id_for_value(None, AgentSessionConfigCategory::Mode, "plan");
    assert!(matches!(
        missing,
        Err(crate::error::StackError::AgentConfigProvision { .. })
    ));
    let unadvertised =
        session_config_id_for_value(Some(&[]), AgentSessionConfigCategory::Mode, "plan");
    assert!(matches!(
        unadvertised,
        Err(crate::error::StackError::AgentConfigProvision { .. })
    ));
}

#[test]
fn the_user_prompt_chunk_carries_the_message_id_and_prompt_id() {
    let payload = user_prompt_chunk_payload(
        "acp_sess_1",
        "msg_user_1",
        "prompt_1",
        ContentBlock::from("hello agent"),
    )
    .expect("payload");
    let value: serde_json::Value = serde_json::from_str(&payload).expect("payload json");
    assert_eq!(value["sessionId"], "acp_sess_1");
    assert_eq!(value["update"]["sessionUpdate"], "user_message_chunk");
    assert_eq!(value["update"]["content"]["type"], "text");
    assert_eq!(value["update"]["content"]["text"], "hello agent");
    assert_eq!(value["update"]["messageId"], "msg_user_1");
    assert_eq!(value["update"]["_meta"]["acpStack"]["promptId"], "prompt_1");
}

#[test]
fn the_user_prompt_chunk_round_trips_as_an_acp_session_update() {
    let payload = user_prompt_chunk_payload(
        "acp_sess_1",
        "msg_user_1",
        "prompt_1",
        ContentBlock::from("round trip"),
    )
    .expect("payload");
    let notification: SessionNotification = serde_json::from_str(&payload).expect("notification");
    let SessionUpdate::UserMessageChunk(chunk) = notification.update else {
        panic!("expected a user message chunk");
    };
    assert_eq!(
        chunk.message_id.map(|id| id.0.to_string()),
        Some("msg_user_1".to_owned())
    );
}

#[test]
fn model_lookup_only_constructs_agent_config_provision() {
    let response = agent_client_protocol::v1::schema::NewSessionResponse::new("session");
    assert!(matches!(
        session_model_selection_for_value(&response, "some-model"),
        Err(crate::error::StackError::AgentConfigProvision { .. })
    ));
}

// A false negative only costs a redundant set; a false positive skips a needed one,
// so every mismatch must read as "not current".
#[test]
fn config_option_is_current_only_for_a_matching_kind_and_value() {
    use agent_client_protocol::v1::schema::{SessionConfigOption, SessionConfigSelectOption};
    let options = vec![
        SessionConfigOption::select(
            "model",
            "Model",
            "boot/model",
            vec![
                SessionConfigSelectOption::new("boot/model", "Boot"),
                SessionConfigSelectOption::new("other/model", "Other"),
            ],
        ),
        SessionConfigOption::boolean("fast", "Fast", true),
    ];
    let value_id = SessionConfigOptionValue::value_id;
    let boolean = |value| SessionConfigOptionValue::Boolean { value };
    let cases = [
        ("model", value_id("boot/model"), true),
        ("model", value_id("other/model"), false),
        ("model", boolean(true), false),
        ("fast", boolean(true), true),
        ("fast", boolean(false), false),
        ("fast", value_id("true"), false),
        ("missing", value_id("boot/model"), false),
    ];
    for (config_id, value, expected) in cases {
        assert_eq!(
            session_config_option_is_current(Some(&options), config_id, &value),
            expected,
            "{config_id} {value:?}"
        );
    }
    assert!(!session_config_option_is_current(
        None,
        "model",
        &value_id("boot/model")
    ));
}

fn response_with_native_modes_only() -> agent_client_protocol::v1::schema::NewSessionResponse {
    use agent_client_protocol::v1::schema::{NewSessionResponse, SessionMode, SessionModeState};
    NewSessionResponse::new("session").modes(SessionModeState::new(
        "default",
        vec![
            SessionMode::new("default", "Default"),
            SessionMode::new("dont_ask", "Don't ask"),
        ],
    ))
}

fn response_with_config_mode_and_native() -> agent_client_protocol::v1::schema::NewSessionResponse {
    use agent_client_protocol::v1::schema::{
        NewSessionResponse, SessionConfigOption, SessionConfigOptionCategory,
        SessionConfigSelectOption, SessionMode, SessionModeState,
    };
    let mode_option = SessionConfigOption::select(
        "mode",
        "Mode",
        "default",
        vec![
            SessionConfigSelectOption::new("default", "Default"),
            SessionConfigSelectOption::new("plan", "Plan"),
        ],
    )
    .category(SessionConfigOptionCategory::Mode);
    NewSessionResponse::new("session")
        .config_options(vec![mode_option])
        .modes(SessionModeState::new(
            "default",
            vec![
                SessionMode::new("default", "Default"),
                SessionMode::new("dont_ask", "Don't ask"),
            ],
        ))
}

// config_options is authoritative: an agent advertising both a mode config
// option and native modes resolves via config_options, unchanged.
#[test]
fn session_mode_selection_prefers_config_option_over_native() {
    let response = response_with_config_mode_and_native();
    assert_eq!(
        session_mode_selection_for_value(&response, "default").expect("resolved"),
        AgentSessionModeSelection::ConfigOption {
            config_id: "mode".to_owned()
        }
    );
}

// With a mode config option present, a value that exists only in the native
// modes lane is rejected, not silently applied: config_options is authoritative
// at the option level, so discovery and resolution never disagree.
#[test]
fn session_mode_selection_ignores_native_when_config_option_present() {
    let response = response_with_config_mode_and_native();
    assert!(matches!(
        session_mode_selection_for_value(&response, "dont_ask"),
        Err(crate::error::StackError::AgentConfigProvision { .. })
    ));
}

#[test]
fn session_mode_selection_falls_back_to_native_modes() {
    let response = response_with_native_modes_only();
    assert_eq!(
        session_mode_selection_for_value(&response, "dont_ask").expect("resolved"),
        AgentSessionModeSelection::NativeMode {
            mode_id: "dont_ask".to_owned()
        }
    );
}

#[test]
fn session_mode_selection_rejects_unknown_native_mode() {
    let response = response_with_native_modes_only();
    assert!(matches!(
        session_mode_selection_for_value(&response, "ghost"),
        Err(crate::error::StackError::AgentConfigProvision { .. })
    ));
}

#[test]
fn session_mode_values_uses_native_when_no_config_option() {
    let response = response_with_native_modes_only();
    assert_eq!(
        session_mode_values(&response).expect("values"),
        vec!["default".to_owned(), "dont_ask".to_owned()]
    );
}

#[test]
fn session_mode_values_prefers_config_option_over_native() {
    let response = response_with_config_mode_and_native();
    assert_eq!(
        session_mode_values(&response).expect("values"),
        vec!["default".to_owned(), "plan".to_owned()]
    );
}

// Pi's thinking levels arrive mildest first; a picker must not see them alphabetized.
#[test]
fn advertised_select_keeps_the_agent_order_and_current_value() {
    let options: Vec<SessionConfigOption> = serde_json::from_str(
        r#"[
                {
                    "id": "thought_level",
                    "name": "Thinking",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "max",
                    "options": [
                        {"value": "off", "name": "off"},
                        {"value": "low", "name": "low"},
                        {"value": "high", "name": "high"},
                        {"value": "low", "name": "low (again)"},
                        {"value": "max", "name": "max"}
                    ]
                }
            ]"#,
    )
    .expect("session config options deserialize");
    let response = agent_client_protocol::v1::schema::NewSessionResponse::new("session")
        .config_options(options);
    assert_eq!(
        session_advertised_select(&response, AgentSessionConfigCategory::Effort)
            .expect("effort lane"),
        AdvertisedSelect {
            values: vec!["off".into(), "low".into(), "high".into(), "max".into()],
            current: "max".to_owned(),
        }
    );
}

#[test]
fn advertised_select_reads_native_modes_without_a_mode_option() {
    let response = response_with_native_modes_only();
    assert_eq!(
        session_advertised_select(&response, AgentSessionConfigCategory::Mode).expect("mode lane"),
        AdvertisedSelect {
            values: vec!["default".into(), "dont_ask".into()],
            current: "default".to_owned(),
        }
    );
    assert!(session_advertised_select(&response, AgentSessionConfigCategory::Effort).is_err());
}

fn response_with_model_option(
    option: agent_client_protocol::v1::schema::SessionConfigOption,
) -> agent_client_protocol::v1::schema::NewSessionResponse {
    agent_client_protocol::v1::schema::NewSessionResponse::new("session")
        .config_options(vec![option])
}

// Advertised order is preserved (not sorted), duplicate values collapse to the
// first occurrence, each ACP select `name` rides along, and ungrouped choices carry no group.
#[test]
fn session_model_choices_preserves_order_and_dedups_by_value() {
    use agent_client_protocol::v1::schema::{
        SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    };
    let response = response_with_model_option(
        SessionConfigOption::select(
            "model",
            "Model",
            "z",
            vec![
                SessionConfigSelectOption::new("z", "Z.ai: GLM 5.3 Flash"),
                SessionConfigSelectOption::new(
                    "openrouter/aion-labs/aion-2.0",
                    "openrouter/aion-labs/aion-2.0",
                ),
                SessionConfigSelectOption::new("z", "later duplicate"),
            ],
        )
        .category(SessionConfigOptionCategory::Model),
    );
    assert_eq!(
        serde_json::to_value(session_model_choices(&response).expect("choices"))
            .expect("choices serialize"),
        serde_json::json!([
            { "value": "z", "name": "Z.ai: GLM 5.3 Flash" },
            {
                "value": "openrouter/aion-labs/aion-2.0",
                "name": "openrouter/aion-labs/aion-2.0"
            },
        ])
    );
    // The value lane still sorts+dedups, unchanged by the shared finder refactor.
    assert_eq!(
        session_model_values(&response).expect("values"),
        vec!["openrouter/aion-labs/aion-2.0".to_owned(), "z".to_owned()]
    );
}

// Grouped options flatten in group order, each choice carrying its group, matching the
// per-session `project_config_options` lane.
#[test]
fn session_model_choices_flattens_groups_in_order() {
    use agent_client_protocol::v1::schema::{
        SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectGroup,
        SessionConfigSelectOption,
    };
    let response = response_with_model_option(
        SessionConfigOption::select(
            "model",
            "Model",
            "two",
            vec![
                SessionConfigSelectGroup::new(
                    "g2",
                    "Group Two",
                    vec![SessionConfigSelectOption::new("two", "Two")],
                ),
                SessionConfigSelectGroup::new(
                    "g1",
                    "Group One",
                    vec![SessionConfigSelectOption::new("one", "One")],
                ),
            ],
        )
        .category(SessionConfigOptionCategory::Model),
    );
    let choices = session_model_choices(&response).expect("choices");
    assert_eq!(
        serde_json::to_value(&choices).expect("choices serialize"),
        serde_json::json!([
            { "value": "two", "name": "Two", "group": { "id": "g2", "name": "Group Two" } },
            { "value": "one", "name": "One", "group": { "id": "g1", "name": "Group One" } },
        ])
    );
    let snapshot = crate::runtime::agent::config_options::project_config_options(
        response.config_options.as_deref().unwrap_or_default(),
    );
    assert_eq!(snapshot[0].options.as_ref(), Some(&choices));
}

// An agent advertising a bare `model`-id option with no category still resolves
// through the id-only match the shared finder preserves.
#[test]
fn session_model_choices_matches_by_id_without_category() {
    use agent_client_protocol::v1::schema::{SessionConfigOption, SessionConfigSelectOption};
    let response = response_with_model_option(SessionConfigOption::select(
        "model",
        "Model",
        "one",
        vec![SessionConfigSelectOption::new("one", "One")],
    ));
    assert_eq!(
        serde_json::to_value(session_model_choices(&response).expect("choices"))
            .expect("choices serialize"),
        serde_json::json!([{ "value": "one", "name": "One" }])
    );
}

#[test]
fn session_model_choices_errors_without_model_option() {
    let response = agent_client_protocol::v1::schema::NewSessionResponse::new("session");
    assert!(matches!(
        session_model_choices(&response),
        Err(crate::error::StackError::AgentConfigProvision { .. })
    ));
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<(String, String, String)>>,
    changes: SessionChangesHandle,
}

impl SessionEventSink for RecordingSink {
    fn capture_session_update<'a>(
        &'a self,
        agent_session_id: &'a str,
        update: &'a SessionUpdate,
    ) -> futures::future::BoxFuture<'a, bool> {
        Box::pin(async move {
            self.changes.apply(agent_session_id, update).await;
            true
        })
    }

    fn append<'a>(
        &'a self,
        session_id: &'a str,
        kind: &'a str,
        payload_json: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            self.events.lock().expect("sink lock").push((
                session_id.to_owned(),
                kind.to_owned(),
                payload_json.to_owned(),
            ));
        })
    }
}

#[derive(Default)]
struct BlockingNotificationSink {
    operations: Mutex<Vec<String>>,
    first_capture_started: tokio::sync::Notify,
    release_first_capture: tokio::sync::Notify,
    first_capture_seen: AtomicBool,
}

impl SessionEventSink for BlockingNotificationSink {
    fn capture_session_update<'a>(
        &'a self,
        _agent_session_id: &'a str,
        update: &'a SessionUpdate,
    ) -> futures::future::BoxFuture<'a, bool> {
        Box::pin(async move {
            let SessionUpdate::ToolCall(tool_call) = update else {
                panic!("test notification must contain a tool call");
            };
            self.operations
                .lock()
                .expect("operations lock")
                .push(format!("capture:{}", tool_call.tool_call_id.0));
            if !self.first_capture_seen.swap(true, Ordering::SeqCst) {
                self.first_capture_started.notify_one();
                self.release_first_capture.notified().await;
            }
            true
        })
    }

    fn append<'a>(
        &'a self,
        _session_id: &'a str,
        _kind: &'a str,
        payload_json: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            let payload: serde_json::Value =
                serde_json::from_str(payload_json).expect("notification payload JSON");
            let tool_call_id = payload["update"]["toolCallId"]
                .as_str()
                .expect("tool call id");
            self.operations
                .lock()
                .expect("operations lock")
                .push(format!("append:{tool_call_id}"));
        })
    }
}

/// Holds every capture until the test releases one permit for it.
struct GatedNotificationSink {
    operations: Mutex<Vec<String>>,
    capture_started: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
}

impl Default for GatedNotificationSink {
    fn default() -> Self {
        Self {
            operations: Mutex::default(),
            capture_started: tokio::sync::Notify::new(),
            gate: tokio::sync::Semaphore::new(0),
        }
    }
}

impl SessionEventSink for GatedNotificationSink {
    fn capture_session_update<'a>(
        &'a self,
        _agent_session_id: &'a str,
        update: &'a SessionUpdate,
    ) -> futures::future::BoxFuture<'a, bool> {
        Box::pin(async move {
            let SessionUpdate::ToolCall(tool_call) = update else {
                panic!("test notification must contain a tool call");
            };
            self.operations
                .lock()
                .expect("operations lock")
                .push(format!("capture:{}", tool_call.tool_call_id.0));
            self.capture_started.notify_one();
            self.gate
                .acquire()
                .await
                .expect("gate stays open for the test")
                .forget();
            true
        })
    }

    fn append<'a>(
        &'a self,
        _session_id: &'a str,
        _kind: &'a str,
        payload_json: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            let payload: serde_json::Value =
                serde_json::from_str(payload_json).expect("notification payload JSON");
            let tool_call_id = payload["update"]["toolCallId"]
                .as_str()
                .expect("tool call id");
            self.operations
                .lock()
                .expect("operations lock")
                .push(format!("append:{tool_call_id}"));
        })
    }
}

fn tool_call_notification(tool_call_id: &str) -> SessionNotification {
    session_tool_call_notification("sess_queue", tool_call_id)
}

fn session_tool_call_notification(session_id: &str, tool_call_id: &str) -> SessionNotification {
    let params = serde_json::json!({
        "sessionId": session_id,
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "title": format!("Edit {tool_call_id}"),
            "kind": "edit",
            "status": "in_progress",
            "content": []
        }
    });
    let notification = AgentNotification::parse_message("session/update", &params)
        .expect("tool call notification should deserialize");
    let AgentNotification::SessionNotification(note) = notification else {
        panic!("tool call should be a session notification");
    };
    note
}

fn fake_request(session_id: &str) -> RequestPermissionRequest {
    RequestPermissionRequest::new(
        SessionId::new(session_id),
        ToolCallUpdate::new(ToolCallId::new("tc_1"), ToolCallUpdateFields::default()),
        vec![PermissionOption::new(
            PermissionOptionId::new("allow"),
            "Allow",
            PermissionOptionKind::AllowOnce,
        )],
    )
}

fn request_with_options(options: Vec<(&str, PermissionOptionKind)>) -> RequestPermissionRequest {
    RequestPermissionRequest::new(
        SessionId::new("sess_auto"),
        ToolCallUpdate::new(ToolCallId::new("tc_auto"), ToolCallUpdateFields::default()),
        options
            .into_iter()
            .map(|(id, kind)| PermissionOption::new(PermissionOptionId::new(id), id, kind))
            .collect::<Vec<_>>(),
    )
}

fn selected_option_id(outcome: RequestPermissionOutcome) -> Option<String> {
    match outcome {
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
            Some(option_id.0.to_string())
        }
        _ => None,
    }
}

#[test]
fn auto_approve_prefers_allow_once_over_allow_always() {
    let request = request_with_options(vec![
        ("deny", PermissionOptionKind::RejectOnce),
        ("allow-always", PermissionOptionKind::AllowAlways),
        ("allow-once", PermissionOptionKind::AllowOnce),
    ]);
    assert_eq!(
        selected_option_id(auto_approve_acp_permission(&request)),
        Some("allow-once".to_owned())
    );
}

#[test]
fn auto_approve_takes_allow_always_when_it_is_the_only_allow() {
    let request = request_with_options(vec![
        ("deny", PermissionOptionKind::RejectAlways),
        ("allow-always", PermissionOptionKind::AllowAlways),
    ]);
    assert_eq!(
        selected_option_id(auto_approve_acp_permission(&request)),
        Some("allow-always".to_owned())
    );
}

#[test]
fn auto_approve_never_selects_reject_options() {
    let request = request_with_options(vec![
        ("deny-once", PermissionOptionKind::RejectOnce),
        ("deny-always", PermissionOptionKind::RejectAlways),
    ]);
    assert_eq!(
        auto_approve_acp_permission(&request),
        RequestPermissionOutcome::Cancelled
    );
}

#[test]
fn auto_approve_cancels_on_empty_options() {
    let request = request_with_options(Vec::new());
    assert_eq!(
        auto_approve_acp_permission(&request),
        RequestPermissionOutcome::Cancelled
    );
}

async fn fresh_service() -> (tempfile::TempDir, PermissionService) {
    fresh_service_with_action(AcpPromptAction::Ask).await
}

async fn fresh_service_with_action(
    acp_prompt_action: AcpPromptAction,
) -> (tempfile::TempDir, PermissionService) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("state.sqlite");
    let store = StateStore::open(&path).expect("open");
    store.migrate().expect("migrate");
    let state = StateHandle::start(store).expect("start state handle");
    let events = EventHub::new();
    (
        dir,
        PermissionService::new(
            state,
            events,
            Duration::from_secs(60),
            PermissionTimeoutAction::Deny,
            acp_prompt_action,
        ),
    )
}

/// Under `approve`, the request is decided as it arrives: the adapter is
/// answered with an option the agent actually offered, and the durable trail
/// records who decided it.
#[tokio::test]
async fn policy_approve_answers_the_request_on_arrival() {
    let (_dir, service) = fresh_service_with_action(AcpPromptAction::Approve).await;
    let sink: Arc<dyn SessionEventSink> = Arc::new(RecordingSink::default());
    let outcome = resolve_acp_permission(&service, &sink, fake_request("sess_policy"), None)
        .await
        .expect("permission response");

    // The selected id is one the agent offered, never a fabricated one.
    assert_eq!(selected_option_id(outcome), Some("allow".to_owned()));
    assert!(
        service.pending(10).await.expect("pending").is_empty(),
        "an answered request never waits"
    );
}

/// An agent that offers no option granting the request has no id for an
/// approval to name, so the request is cancelled on arrival and never waits.
#[tokio::test]
async fn policy_approve_cancels_at_once_when_no_option_grants() {
    let (_dir, service) = fresh_service_with_action(AcpPromptAction::Approve).await;
    let request = request_with_options(vec![
        ("deny-once", PermissionOptionKind::RejectOnce),
        ("deny-always", PermissionOptionKind::RejectAlways),
    ]);
    let sink: Arc<dyn SessionEventSink> = Arc::new(RecordingSink::default());

    let outcome = resolve_acp_permission(&service, &sink, request, None)
        .await
        .expect("permission response");

    assert_eq!(outcome, RequestPermissionOutcome::Cancelled);
    assert!(service.pending(10).await.expect("pending").is_empty());
}

/// Only agent-raised requests are answered by the knob; a mediated command's
/// request still waits for its own decision.
#[tokio::test]
async fn policy_approve_leaves_command_requests_asking() {
    let (_dir, service) = fresh_service_with_action(AcpPromptAction::Approve).await;
    let (record, mut receiver) = service
        .request(NewPermission {
            source: PermissionSource::Command,
            requester: Some("cmd_policy".to_owned()),
            subject_id: Some("cmd_policy".to_owned()),
            detail: serde_json::json!({ "command": "sudo apt update" }),
        })
        .await
        .expect("request");
    assert_eq!(record.status, "pending");
    assert!(
        record.expires_at.is_some(),
        "a command request keeps its expiry timer"
    );
    assert!(
        receiver.try_recv().is_err(),
        "nothing may decide a command request on arrival"
    );

    let pending = service.pending(10).await.expect("pending");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].source, "command");
}

#[tokio::test]
async fn approve_passthrough_returns_selected_option() {
    let (_dir, service) = fresh_service().await;
    let request = fake_request("sess_test");
    let service_for_task = service.clone();
    let sink: Arc<dyn SessionEventSink> = Arc::new(RecordingSink::default());
    let outcome_task = tokio::spawn(async move {
        resolve_acp_permission(&service_for_task, &sink, request, None).await
    });

    // Drain the new permission row, then approve it.
    let mut id = None;
    for _ in 0..50 {
        let pending = service.pending(10).await.expect("pending");
        if let Some(first) = pending.first() {
            id = Some(first.id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let perm_id = id.expect("permission row must appear");
    service
        .approve(&perm_id, Some("allow".to_owned()), None, "session-key")
        .await
        .expect("approve");

    let outcome = outcome_task
        .await
        .expect("task joins")
        .expect("permission response");
    match outcome {
        RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
            assert_eq!(option_id.0.as_ref(), "allow");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn deny_passthrough_returns_cancelled() {
    let (_dir, service) = fresh_service().await;
    let request = fake_request("sess_test");
    let service_for_task = service.clone();
    let sink: Arc<dyn SessionEventSink> = Arc::new(RecordingSink::default());
    let outcome_task = tokio::spawn(async move {
        resolve_acp_permission(&service_for_task, &sink, request, None).await
    });

    let mut id = None;
    for _ in 0..50 {
        let pending = service.pending(10).await.expect("pending");
        if let Some(first) = pending.first() {
            id = Some(first.id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let perm_id = id.expect("permission row must appear");
    service
        .deny(&perm_id, None, "session-key")
        .await
        .expect("deny");

    let outcome = outcome_task
        .await
        .expect("task joins")
        .expect("permission response");
    assert!(matches!(outcome, RequestPermissionOutcome::Cancelled));
}

#[test]
fn session_config_helpers_validate_select_values_by_category() {
    let options: Vec<SessionConfigOption> = serde_json::from_str(
        r#"[
                {
                    "id": "agent-model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "openai/gpt-5.5",
                    "options": [
                        {"value": "openai/gpt-5.5", "name": "GPT-5.5"},
                        {"value": "anthropic/claude-sonnet-4-5", "name": "Claude Sonnet 4.5"}
                    ]
                },
                {
                    "id": "mode",
                    "name": "Mode",
                    "category": "mode",
                    "type": "select",
                    "currentValue": "smart",
                    "options": [
                        {"value": "smart", "name": "Smart"},
                        {"value": "fast", "name": "Fast"}
                    ]
                }
            ]"#,
    )
    .expect("session config options deserialize");

    let model_id = session_config_id_for_value(
        Some(&options),
        AgentSessionConfigCategory::Model,
        "openai/gpt-5.5",
    )
    .expect("model value should be accepted");
    assert_eq!(model_id, "agent-model");
    assert_eq!(
        session_config_values(Some(&options), AgentSessionConfigCategory::Mode)
            .expect("mode values"),
        ["fast", "smart"]
    );
    let err = session_config_id_for_value(
        Some(&options),
        AgentSessionConfigCategory::Model,
        "openai/not-advertised",
    )
    .expect_err("unknown model should be rejected");
    assert!(err.to_string().contains("openai/not-advertised"));
}

#[test]
fn effort_values_match_by_thought_level_category_and_by_id_fallback() {
    // codex-acp's shape: id `reasoning_effort` under `thought_level`.
    let by_category: Vec<SessionConfigOption> = serde_json::from_str(
        r#"[
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning Effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "medium",
                    "options": [
                        {"value": "low", "name": "Low"},
                        {"value": "medium", "name": "Medium"},
                        {"value": "high", "name": "High"}
                    ]
                }
            ]"#,
    )
    .expect("session config options deserialize");
    assert_eq!(
        session_config_values(Some(&by_category), AgentSessionConfigCategory::Effort)
            .expect("effort values"),
        ["high", "low", "medium"]
    );
    assert_eq!(
        session_config_id_for_value(
            Some(&by_category),
            AgentSessionConfigCategory::Effort,
            "high"
        )
        .expect("advertised effort should be accepted"),
        "reasoning_effort"
    );

    // `effort` is claude-agent-acp's spelling, and it carries no category.
    let by_id: Vec<SessionConfigOption> = serde_json::from_str(
        r#"[
                {
                    "id": "effort",
                    "name": "Effort",
                    "type": "select",
                    "currentValue": "default",
                    "options": [
                        {"value": "default", "name": "Default"},
                        {"value": "max", "name": "Max"}
                    ]
                }
            ]"#,
    )
    .expect("session config options deserialize");
    assert_eq!(
        session_config_values(Some(&by_id), AgentSessionConfigCategory::Effort)
            .expect("effort values"),
        ["default", "max"]
    );
}

#[test]
fn typed_lane_matching_skips_boolean_options() {
    // An agent may ship a boolean option under a typed category, but the typed
    // lanes only speak select values, so the match falls through to the twin.
    let options: Vec<SessionConfigOption> = serde_json::from_str(
        r#"[
                {
                    "id": "thinking_toggle",
                    "name": "Thinking",
                    "category": "thought_level",
                    "type": "boolean",
                    "currentValue": false
                },
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning Effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "medium",
                    "options": [
                        {"value": "low", "name": "Low"},
                        {"value": "medium", "name": "Medium"}
                    ]
                }
            ]"#,
    )
    .expect("session config options deserialize");
    assert_eq!(
        session_config_values(Some(&options), AgentSessionConfigCategory::Effort)
            .expect("effort values come from the select twin"),
        ["low", "medium"]
    );
    assert_eq!(
        session_config_id_for_value(Some(&options), AgentSessionConfigCategory::Effort, "low")
            .expect("select value accepted"),
        "reasoning_effort"
    );
}

#[test]
fn session_model_helpers_reject_removed_legacy_model_state() {
    // ACP v1 dropped the pre-1.0 `models` session state, so an agent stuck on
    // the legacy shape must get a provisioning error, not silent acceptance.
    let response: NewSessionResponse = serde_json::from_str(
        r#"{
                "sessionId": "sess_legacy",
                "models": {
                    "currentModelId": "opencode-go/deepseek-v4.1-flash",
                    "availableModels": [
                        {
                            "modelId": "opencode-go/deepseek-v4.1-flash",
                            "name": "DeepSeek V4.1 Flash"
                        }
                    ]
                }
            }"#,
    )
    .expect("unknown fields are ignored on deserialize");

    let err = session_model_values(&response).expect_err("legacy models must be rejected");
    assert!(err.to_string().contains("model"));
    let err = session_model_selection_for_value(&response, "opencode-go/deepseek-v4.1-flash")
        .expect_err("legacy model selection must be rejected");
    assert!(err.to_string().contains("opencode-go/deepseek-v4.1-flash"));
}

#[test]
fn air_fork_point_meta_carries_the_versioned_jetbrains_key() {
    let meta = air_fork_point_meta("msg_previous_turn");
    assert_eq!(
        air_fork_point_message_id(Some(&meta)),
        Some("msg_previous_turn")
    );
    assert_eq!(
        serde_json::to_value(&meta).expect("meta json")["jetbrains"]["air"]["fork"]["version"],
        serde_json::json!(1)
    );
}

const FORK_INSTRUCTIONS: ForkExtensions<'static> = ForkExtensions {
    instructions: Some("Keep to reading."),
    trim: false,
};

#[test]
fn fork_extensions_ride_beside_the_air_fork_point() {
    let meta = fork_request_meta(
        Some("msg_previous_turn"),
        None,
        ForkExtensions {
            trim: true,
            ..FORK_INSTRUCTIONS
        },
    )
    .expect("fork meta");
    assert_eq!(
        air_fork_point_message_id(Some(&meta)),
        Some("msg_previous_turn")
    );
    assert_eq!(
        serde_json::to_value(&meta).expect("meta json")["acpStack"],
        serde_json::json!({ "forkInstructions": "Keep to reading.", "forkTrim": true })
    );
}

#[test]
fn fork_extensions_alone_make_the_whole_fork_meta() {
    let meta = fork_request_meta(None, None, FORK_INSTRUCTIONS).expect("fork meta");
    assert_eq!(
        serde_json::to_value(&meta).expect("meta json"),
        serde_json::json!({ "acpStack": { "forkInstructions": "Keep to reading." } })
    );
    let trimmed = ForkExtensions {
        trim: true,
        ..ForkExtensions::default()
    };
    assert_eq!(
        serde_json::to_value(fork_request_meta(None, None, trimmed).expect("fork meta"))
            .expect("meta json"),
        serde_json::json!({ "acpStack": { "forkTrim": true } })
    );
    assert_eq!(
        fork_request_meta(None, None, ForkExtensions::default()),
        None
    );
    assert_eq!(
        fork_request_meta(Some("msg_previous_turn"), None, ForkExtensions::default()),
        Some(air_fork_point_meta("msg_previous_turn"))
    );
}

#[test]
fn a_head_fork_cursor_rides_beside_the_fork_extensions() {
    let meta =
        fork_request_meta(None, Some("cursor_prompt_2"), FORK_INSTRUCTIONS).expect("fork meta");
    assert_eq!(
        serde_json::to_value(&meta).expect("meta json"),
        serde_json::json!({ "acpStack": {
            "forkThroughCursorId": "cursor_prompt_2",
            "forkInstructions": "Keep to reading.",
        } })
    );
}

#[test]
fn air_fork_point_of_another_version_is_not_read_back() {
    let mut meta = Meta::new();
    meta.insert(
        "jetbrains".to_owned(),
        serde_json::json!({ "air": { "fork": { "version": 2, "messageId": "msg" } } }),
    );
    assert_eq!(air_fork_point_message_id(Some(&meta)), None);
}

#[tokio::test]
async fn usage_update_notifications_deserialize_and_enqueue() {
    let params = serde_json::json!({
        "sessionId": "sess_usage",
        "update": {
            "sessionUpdate": "usage_update",
            "used": 128,
            "size": 4096,
            "cost": {
                "amount": 0.25,
                "currency": "USD"
            }
        }
    });
    let notification = AgentNotification::parse_message("session/update", &params)
        .expect("usage_update notification should deserialize");
    let AgentNotification::SessionNotification(note) = notification else {
        panic!("usage_update should be a session notification");
    };
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);
    enqueue_session_notification(&queue, Arc::clone(&drain), note).await;
    drain.wait_idle().await;

    let events = sink.events.lock().expect("sink events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "sess_usage");
    assert_eq!(events[0].1, "session.update");
    assert!(events[0].2.contains(r#""sessionUpdate":"usage_update""#));
}

#[tokio::test]
async fn diff_notification_updates_transient_snapshot_and_preserves_raw_event() {
    let params = serde_json::json!({
        "sessionId": "sess_diff",
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1",
            "title": "Edit secret file",
            "kind": "edit",
            "status": "completed",
            "content": [{
                "type": "diff",
                "path": "/workspace/.env",
                "oldText": "TOKEN=old",
                "newText": "TOKEN=new",
                "_meta": {"source": "agent"}
            }]
        }
    });
    let notification = AgentNotification::parse_message("session/update", &params)
        .expect("diff notification should deserialize");
    let AgentNotification::SessionNotification(note) = notification else {
        panic!("diff should be a session notification");
    };
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);
    enqueue_session_notification(&queue, Arc::clone(&drain), note).await;
    drain.wait_idle().await;

    let snapshot =
        serde_json::to_value(sink.changes.snapshot("sess_diff").await).expect("snapshot JSON");
    assert_eq!(
        snapshot["tool_calls"][0]["content"][0]["path"],
        "/workspace/.env"
    );
    assert_eq!(
        snapshot["tool_calls"][0]["content"][0]["newText"],
        "TOKEN=new"
    );
    let events = sink.events.lock().expect("sink events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "sess_diff");
    assert!(events[0].2.contains(r#""oldText":"TOKEN=old""#));
    assert!(events[0].2.contains(r#""newText":"TOKEN=new""#));
}

#[tokio::test]
async fn queued_notification_survives_backpressured_producer_cancellation_in_fifo_order() {
    let sink = Arc::new(BlockingNotificationSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);

    enqueue_session_notification(&queue, Arc::clone(&drain), tool_call_notification("first")).await;
    sink.first_capture_started.notified().await;

    let second_queue = queue.clone();
    let second_drain = Arc::clone(&drain);
    let mut second_enqueue = tokio::spawn(async move {
        enqueue_session_notification(
            &second_queue,
            second_drain,
            tool_call_notification("second"),
        )
        .await;
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut second_enqueue)
            .await
            .is_err(),
        "second producer should backpressure after transferring queue ownership"
    );
    second_enqueue.abort();
    let _ = second_enqueue.await;

    sink.release_first_capture.notify_one();
    drain.wait_idle().await;

    assert_eq!(
        *sink.operations.lock().expect("operations lock"),
        [
            "capture:first",
            "append:first",
            "capture:second",
            "append:second"
        ]
    );
}

#[tokio::test]
async fn received_before_now_barrier_releases_once_earlier_rows_are_appended_while_later_ones_stream()
 {
    let sink = Arc::new(GatedNotificationSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);

    enqueue_session_notification(&queue, Arc::clone(&drain), tool_call_notification("first")).await;
    sink.capture_started.notified().await;

    let mut barrier = Box::pin(drain.wait_received_before_now());
    assert!(
        futures::poll!(barrier.as_mut()).is_pending(),
        "the barrier must wait for the notification already in the worker"
    );

    let second_queue = queue.clone();
    let second_drain = Arc::clone(&drain);
    let second_enqueue = tokio::spawn(async move {
        enqueue_session_notification(
            &second_queue,
            second_drain,
            tool_call_notification("second"),
        )
        .await;
    });

    sink.gate.add_permits(1);
    sink.capture_started.notified().await;
    tokio::time::timeout(Duration::from_secs(1), barrier)
        .await
        .expect("a notification entered after the barrier must not hold it");
    assert_eq!(
        *sink.operations.lock().expect("operations lock"),
        ["capture:first", "append:first", "capture:second"]
    );

    sink.gate.add_permits(1);
    second_enqueue.await.expect("second enqueue task");
    drain.wait_idle().await;
}

const OPENING_SESSION_ID: &str = "sess_opening";
const OTHER_SESSION_ID: &str = "sess_other";

/// Register `agent_session_id` the way the ordered `session/new` callback does.
fn expect_session(
    queue: &SessionNotificationSender,
    agent_session_id: &str,
) -> PendingSessionUpdates {
    queue
        .send(SessionQueueItem::Expect {
            agent_session_id: agent_session_id.to_owned(),
        })
        .expect("worker running");
    PendingSessionUpdates::held(queue.clone(), agent_session_id.to_owned())
}

/// Tool call ids of the recorded rows, as `session:tool_call_id`.
fn recorded_tool_calls(sink: &RecordingSink) -> Vec<String> {
    sink.events
        .lock()
        .expect("sink events")
        .iter()
        .map(|(session_id, _, payload)| {
            let payload: serde_json::Value = serde_json::from_str(payload).expect("payload JSON");
            format!(
                "{session_id}:{}",
                payload["update"]["toolCallId"]
                    .as_str()
                    .expect("tool call id")
            )
        })
        .collect()
}

#[tokio::test]
async fn updates_for_an_opening_session_are_held_until_release_and_land_in_arrival_order() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);
    let pending = expect_session(&queue, OPENING_SESSION_ID);

    for (session_id, tool_call_id) in [
        (OPENING_SESSION_ID, "first"),
        (OTHER_SESSION_ID, "unrelated"),
        (OPENING_SESSION_ID, "second"),
    ] {
        enqueue_session_notification(
            &queue,
            Arc::clone(&drain),
            session_tool_call_notification(session_id, tool_call_id),
        )
        .await;
    }
    tokio::time::timeout(Duration::from_secs(1), drain.wait_idle())
        .await
        .expect("held updates must not count as in flight");
    assert_eq!(recorded_tool_calls(&sink), ["sess_other:unrelated"]);

    pending.release("local_opening").await;
    enqueue_session_notification(
        &queue,
        Arc::clone(&drain),
        session_tool_call_notification(OPENING_SESSION_ID, "after"),
    )
    .await;
    drain.wait_idle().await;

    assert_eq!(
        recorded_tool_calls(&sink),
        [
            "sess_other:unrelated",
            "sess_opening:first",
            "sess_opening:second",
            "sess_opening:after"
        ]
    );
}

#[tokio::test]
async fn dropping_the_claim_discards_held_updates_and_later_ones_take_the_normal_path() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);
    let pending = expect_session(&queue, OPENING_SESSION_ID);

    enqueue_session_notification(
        &queue,
        Arc::clone(&drain),
        session_tool_call_notification(OPENING_SESSION_ID, "held"),
    )
    .await;
    drop(pending);
    enqueue_session_notification(
        &queue,
        Arc::clone(&drain),
        session_tool_call_notification(OPENING_SESSION_ID, "later"),
    )
    .await;
    drain.wait_idle().await;

    assert_eq!(recorded_tool_calls(&sink), ["sess_opening:later"]);
}

#[tokio::test]
async fn an_overflowing_session_discards_everything_held_until_release() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);
    let pending = expect_session(&queue, OPENING_SESSION_ID);

    for index in 0..=HELD_SESSION_UPDATES_PER_SESSION {
        enqueue_session_notification(
            &queue,
            Arc::clone(&drain),
            session_tool_call_notification(OPENING_SESSION_ID, &format!("held_{index}")),
        )
        .await;
    }
    enqueue_session_notification(
        &queue,
        Arc::clone(&drain),
        session_tool_call_notification(OPENING_SESSION_ID, "after_overflow"),
    )
    .await;
    pending.release("local_opening").await;
    enqueue_session_notification(
        &queue,
        Arc::clone(&drain),
        session_tool_call_notification(OPENING_SESSION_ID, "after_release"),
    )
    .await;
    drain.wait_idle().await;

    assert_eq!(recorded_tool_calls(&sink), ["sess_opening:after_release"]);
}

#[tokio::test]
async fn the_total_cap_bounds_held_updates_across_sessions() {
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn SessionEventSink> = sink.clone();
    let drain = Arc::new(NotificationDrain::default());
    let queue = spawn_session_notification_queue(sink_dyn, AcpPermissionPolicy::Cancel);
    let session_count = HELD_SESSION_UPDATES_TOTAL / HELD_SESSION_UPDATES_PER_SESSION;
    let mut claims = Vec::new();
    for session in 0..=session_count {
        claims.push(expect_session(&queue, &format!("sess_{session}")));
    }
    for session in 0..session_count {
        for index in 0..HELD_SESSION_UPDATES_PER_SESSION {
            enqueue_session_notification(
                &queue,
                Arc::clone(&drain),
                session_tool_call_notification(&format!("sess_{session}"), &format!("u{index}")),
            )
            .await;
        }
    }
    let over_cap_session = format!("sess_{session_count}");
    enqueue_session_notification(
        &queue,
        Arc::clone(&drain),
        session_tool_call_notification(&over_cap_session, "over_cap"),
    )
    .await;
    for (session, claim) in claims.into_iter().enumerate() {
        claim.release(&format!("local_{session}")).await;
    }
    drain.wait_idle().await;

    let recorded = recorded_tool_calls(&sink);
    assert_eq!(recorded.len(), HELD_SESSION_UPDATES_TOTAL);
    assert!(!recorded.contains(&format!("{over_cap_session}:over_cap")));
}

const FS_SESSION_ID: &str = "sess_fs";

fn fs_context(cwd: &Path, state: Option<StateHandle>) -> AcpFsContext {
    AcpFsContext {
        anchor: Arc::new(
            crate::workload_fs::Anchor::open_with(
                cwd,
                crate::workload_fs::LinkPolicy::Follow { contained: true },
            )
            .expect("anchor"),
        ),
        cwd: cwd.to_path_buf(),
        sandbox: crate::runtime::sandbox::SandboxProfile::default(),
        state,
        sink: Arc::new(RecordingSink::default()),
    }
}

fn read_request(path: &Path) -> ReadTextFileRequest {
    ReadTextFileRequest::new(SessionId::new(FS_SESSION_ID), path)
}

fn write_request(path: &Path, content: &str) -> WriteTextFileRequest {
    WriteTextFileRequest::new(SessionId::new(FS_SESSION_ID), path, content)
}

fn assert_invalid_params(error: &AcpFsError) {
    assert_eq!(
        error.code,
        AcpFsError::invalid_params().code,
        "expected invalid_params, got {error:?}"
    );
}

#[tokio::test]
async fn fs_handlers_round_trip_a_file_through_both_cwd_spellings_and_audit_the_write() {
    use std::os::unix::fs::PermissionsExt as _;

    let cwd = tempfile::tempdir().expect("cwd");
    std::fs::create_dir(cwd.path().join("notes")).expect("notes");
    let state_dir = tempfile::tempdir().expect("state dir");
    let store = StateStore::open(state_dir.path().join("state.sqlite")).expect("open");
    store.migrate().expect("migrate");
    let state = StateHandle::start(store).expect("start state handle");
    let context = fs_context(cwd.path(), Some(state.clone()));
    let canonical = context.anchor.path().join("notes/lines.txt");

    handle_write_text_file(
        &context,
        write_request(&cwd.path().join("notes/lines.txt"), "one\ntwo\nthree\n"),
    )
    .await
    .expect("write through the configured spelling");
    let mut request = read_request(&canonical);
    request.line = Some(2);
    request.limit = Some(1);
    let response = handle_read_text_file(&context, request)
        .await
        .expect("read through the canonical spelling");

    assert_eq!(response.content, "two");
    let mode = std::fs::metadata(&canonical)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, crate::workload_fs::OWNER_ONLY_FILE_MODE);
    let events = state
        .read(|store| {
            store.query_events(crate::state::LogFilter {
                limit: 10,
                kind: Some("fs.write"),
                ..Default::default()
            })
        })
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    assert!(events[0].payload_json.contains("lines.txt"));
}

#[tokio::test]
async fn fs_handlers_refuse_a_cwd_swapped_for_a_symlink_outside_it() {
    let parent = tempfile::tempdir().expect("parent");
    let cwd = parent.path().join("cwd");
    std::fs::create_dir(&cwd).expect("cwd");
    let outside = tempfile::tempdir().expect("outside");
    std::fs::write(outside.path().join("secret"), "outside").expect("secret");
    let context = fs_context(&cwd, None);

    let moved = parent.path().join("moved");
    std::fs::rename(&cwd, &moved).expect("move the original cwd away");
    std::os::unix::fs::symlink(outside.path(), &cwd).expect("plant the swap");

    let write = handle_write_text_file(&context, write_request(&cwd.join("planted"), "agent"))
        .await
        .expect_err("the swapped-in directory is never written");
    let read = handle_read_text_file(&context, read_request(&cwd.join("secret")))
        .await
        .expect_err("the swapped-in directory is never read");

    assert_invalid_params(&write);
    assert_invalid_params(&read);
    assert!(!moved.join("planted").exists());
    assert!(!outside.path().join("planted").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires CAP_SETUID/CAP_SETGID and ACPS_TEST_WORKLOAD_USER"]
async fn fs_handlers_follow_links_as_the_workload_identity() {
    use std::os::unix::fs::PermissionsExt as _;

    let user = std::env::var("ACPS_TEST_WORKLOAD_USER").expect("ACPS_TEST_WORKLOAD_USER");
    let sandbox = crate::runtime::sandbox::SandboxProfile::resolve(&crate::config::SandboxConfig {
        workload_user: Some(user),
        ..crate::config::SandboxConfig::default()
    })
    .expect("the workload user must resolve");
    let cwd = tempfile::tempdir().expect("cwd");
    std::fs::set_permissions(cwd.path(), std::fs::Permissions::from_mode(0o777))
        .expect("open the cwd to the workload user");
    let private = cwd.path().join("private");
    std::fs::create_dir(&private).expect("private");
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))
        .expect("runtime-only dir");
    std::fs::write(private.join("secret"), "runtime").expect("secret");
    std::os::unix::fs::symlink(private.join("secret"), cwd.path().join("planted"))
        .expect("planted link");
    let context = AcpFsContext {
        sandbox,
        ..fs_context(cwd.path(), None)
    };

    handle_write_text_file(
        &context,
        write_request(&cwd.path().join("AGENTS.md"), "rules\n"),
    )
    .await
    .expect("seed as the identity");
    std::os::unix::fs::symlink("AGENTS.md", cwd.path().join("CLAUDE.md")).expect("link");
    let read = handle_read_text_file(&context, read_request(&cwd.path().join("CLAUDE.md")))
        .await
        .expect("read through the link");
    assert_eq!(read.content, "rules\n");
    handle_write_text_file(
        &context,
        write_request(&cwd.path().join("CLAUDE.md"), "updated\n"),
    )
    .await
    .expect("write through the link");
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("AGENTS.md")).expect("target"),
        "updated\n"
    );

    let denied_read = handle_read_text_file(&context, read_request(&cwd.path().join("planted")))
        .await
        .expect_err("runtime-only target");
    let denied_write = handle_write_text_file(
        &context,
        write_request(&cwd.path().join("planted"), "planted"),
    )
    .await
    .expect_err("runtime-only target");
    for denied in [&denied_read, &denied_write] {
        assert_invalid_params(denied);
        assert!(
            format!("{denied:?}").contains("permission denied"),
            "{denied:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(private.join("secret")).expect("secret"),
        "runtime"
    );
}

#[tokio::test]
async fn fs_handlers_read_and_write_through_a_link_inside_the_cwd() {
    let cwd = tempfile::tempdir().expect("cwd");
    std::fs::write(cwd.path().join("AGENTS.md"), "rules\n").expect("target");
    std::os::unix::fs::symlink("AGENTS.md", cwd.path().join("CLAUDE.md")).expect("link");
    let context = fs_context(cwd.path(), None);

    let read = handle_read_text_file(&context, read_request(&cwd.path().join("CLAUDE.md")))
        .await
        .expect("read through the link");
    assert_eq!(read.content, "rules\n");
    handle_write_text_file(
        &context,
        write_request(&cwd.path().join("CLAUDE.md"), "updated\n"),
    )
    .await
    .expect("write through the link");

    assert_eq!(
        std::fs::read_to_string(cwd.path().join("AGENTS.md")).expect("target"),
        "updated\n"
    );
    assert!(
        std::fs::symlink_metadata(cwd.path().join("CLAUDE.md"))
            .expect("link kept")
            .file_type()
            .is_symlink()
    );
}

#[tokio::test]
async fn fs_handlers_refuse_paths_outside_the_cwd() {
    let cwd = tempfile::tempdir().expect("cwd");
    let context = fs_context(cwd.path(), None);

    let outside = handle_write_text_file(
        &context,
        write_request(Path::new("/etc/acp-stack-escape-attempt"), "x"),
    )
    .await
    .expect_err("outside the cwd");
    assert_invalid_params(&outside);
    let traversal = handle_read_text_file(&context, read_request(&cwd.path().join("../escape")))
        .await
        .expect_err("traversal");
    assert_invalid_params(&traversal);
}
