#![cfg(feature = "test-fixtures")]

//! Session lifecycle coverage: create/fork/load/resume/close, cwd containment,
//! and the full create → list → get → prompt → poll → close round trip.

mod common;

use std::time::Duration;

use acp_stack::config::{
    AgentConfigOptionValue, ArrayTargetConfig, Config, HttpHeaderRef, McpHttpServer,
    McpServerConfig, McpStdioServer,
};
use acp_stack::secrets::SecretStore;
use acp_stack::state::{NewPermissionRequest, NewPromptRecord, NewSessionRecord};
use common::sessions::{
    AIR_TURN_ANCHOR, Harness, admin_bearer, create_session, http, session_bearer,
    write_adapter_registry_override, write_air_registry_override,
};
use reqwest::StatusCode;
use serde_json::{Value, json};

#[tokio::test]
async fn create_session_accepts_existing_cwd_under_workspace() {
    let harness = Harness::spawn().await;
    let inner = harness.workspace_root.join("inner");
    std::fs::create_dir(&inner).expect("inner dir");
    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({ "cwd": inner.to_string_lossy() }))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let canonical_inner = inner.canonicalize().expect("canonical inner");
    assert_eq!(
        body["data"]["cwd"],
        canonical_inner.to_string_lossy().as_ref()
    );
}

#[tokio::test]
async fn create_session_rejects_symlink_cwd_escape() {
    let harness = Harness::spawn().await;
    let outside = tempfile::tempdir().expect("outside");
    let link = harness.workspace_root.join("outside-link");
    std::os::unix::fs::symlink(outside.path(), &link).expect("symlink");
    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({ "cwd": link.to_string_lossy() }))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "prompt.body_invalid");
    assert_eq!(body["error"]["message"], "session cwd is invalid");
    assert_eq!(
        body["error"]["details"]["reason"],
        "session cwd must be under workspace.root"
    );
}

#[tokio::test]
async fn create_session_applies_model_with_custom_config_option_id() {
    // The session boots on another model, so the configured one must be set through the
    // custom-id option; the placebo refuses the prompt unless that set arrived.
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--config-option-select".to_owned(),
            "agent-model@model=boot/model:boot/model,deepseek/deepseek-v4.1-flash".to_owned(),
            "--expect-config-option".to_owned(),
            "agent-model=deepseek/deepseek-v4.1-flash".to_owned(),
        ]);
        config.agent.model = Some("deepseek/deepseek-v4.1-flash".to_owned());
    })
    .await;
    let session_id = create_session(&harness).await;
    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "model should already be set" }))
        .send()
        .await
        .expect("prompt");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn create_session_applies_native_mode_via_set_mode() {
    // A mode advertised only in the native `modes` field (not a config option) is
    // applied through `session/set_mode`, so it must land applied, not `ignored`.
    // The placebo rejects an unadvertised mode id, so a wrong id on the wire would
    // fail the create instead of passing silently.
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--session-mode".to_owned(),
            "default".to_owned(),
            "--session-mode".to_owned(),
            "dont_ask".to_owned(),
            "--session-mode-current".to_owned(),
            "default".to_owned(),
            // The placebo rejects a prompt unless this mode was applied through
            // session/set_mode first, so a silent no-op in the NativeMode arm
            // fails the prompt below instead of passing on an empty `ignored`.
            "--expect-mode".to_owned(),
            "dont_ask".to_owned(),
        ]);
        config.agent.mode = Some("dont_ask".to_owned());
    })
    .await;

    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    // Empty `ignored` is omitted from the JSON, so absent means nothing was
    // ignored; a softened mode would appear here as an `agent.mode` entry.
    let applied = body["data"]["ignored"]
        .as_array()
        .is_none_or(|entries| entries.is_empty());
    assert!(
        applied,
        "native mode must apply via session/set_mode, not be ignored: {body}"
    );

    // Prove the mode was actually applied on the wire, not merely resolved: the
    // placebo fails this prompt unless `dont_ask` reached it via session/set_mode.
    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
    let prompt = http()
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "mode should already be set" }))
        .send()
        .await
        .expect("prompt");
    assert_eq!(prompt.status(), StatusCode::OK);
}

/// Text the placebo's `--emit-update-after-answer` chunk carries for each method.
const AFTER_SESSION_NEW: &str = "after-answer:session/new";
const AFTER_SET_CONFIG_OPTION: &str = "after-answer:session/set_config_option";
const AFTER_SESSION_FORK: &str = "after-answer:session/fork";

fn emit_update_after_answer(config: &mut Config) {
    config
        .agent
        .args
        .push("--emit-update-after-answer".to_owned());
}

/// The text of an `agent_message_chunk` row, when the event is one.
fn agent_chunk_text(event: &Value) -> Option<String> {
    let payload: Value = serde_json::from_str(event["payload_json"].as_str()?).ok()?;
    if payload["update"]["sessionUpdate"] != "agent_message_chunk" {
        return None;
    }
    Some(payload["update"]["content"]["text"].as_str()?.to_owned())
}

fn position_of_chunk(events: &[Value], text: &str) -> usize {
    events
        .iter()
        .position(|event| agent_chunk_text(event).as_deref() == Some(text))
        .unwrap_or_else(|| panic!("`{text}` is missing from the log: {events:#?}"))
}

fn position_of_kind(events: &[Value], kind: &str) -> usize {
    events
        .iter()
        .position(|event| event["kind"] == kind)
        .unwrap_or_else(|| panic!("no `{kind}` row in the log: {events:#?}"))
}

#[tokio::test]
async fn updates_sent_while_a_session_is_created_land_in_its_log_before_the_first_prompt() {
    let harness = Harness::spawn_with(|config| {
        emit_update_after_answer(config);
        config.agent.args.extend([
            "--config-option-select".to_owned(),
            "agent-model@model=boot/model:boot/model,deepseek/deepseek-v4.1-flash".to_owned(),
        ]);
        config.agent.model = Some("deepseek/deepseek-v4.1-flash".to_owned());
    })
    .await;
    let session_id = create_session(&harness).await;
    // Submitted with no wait after create: the held updates must already be queued
    // ahead of the prompt's own user chunk.
    submit_and_settle(&harness, &session_id, "first turn").await;

    let events = log_after_turns(&harness, &session_id, 1).await;
    let created = position_of_kind(&events, "session.created");
    let after_new = position_of_chunk(&events, AFTER_SESSION_NEW);
    let after_set = position_of_chunk(&events, AFTER_SET_CONFIG_OPTION);
    let user_chunk = events
        .iter()
        .position(|event| chunk_kind(event).as_deref() == Some("user_message_chunk"))
        .expect("the prompt's user chunk is logged");
    assert!(
        created < after_new && after_new < after_set && after_set < user_chunk,
        "expected session.created < new < set_config_option < user chunk: {events:#?}"
    );
}

#[tokio::test]
async fn updates_sent_while_a_session_is_forked_land_in_the_child_log_after_its_fork_marker() {
    let harness = Harness::spawn_with(emit_update_after_answer).await;
    let session_id = create_session(&harness).await;
    let child_id = fork_at(&harness, &session_id, None).await;
    submit_and_settle(&harness, &child_id, "child turn").await;

    let events = log_after_turns(&harness, &child_id, 1).await;
    let forked = position_of_kind(&events, "session.forked");
    let after_fork = position_of_chunk(&events, AFTER_SESSION_FORK);
    let user_chunk = forked
        + events[forked..]
            .iter()
            .position(|event| chunk_kind(event).as_deref() == Some("user_message_chunk"))
            .expect("the child prompt's user chunk is logged");
    assert!(
        forked < after_fork && after_fork < user_chunk,
        "expected session.forked < fork update < child user chunk: {events:#?}"
    );
}

#[tokio::test]
async fn full_lifecycle_create_list_get_prompt_poll_close() {
    let harness = Harness::spawn().await;
    let client = http();

    let session_id = create_session(&harness).await;

    let list: Value = client
        .get(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("list json");
    let ids: Vec<&str> = list["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(ids.contains(&session_id.as_str()), "list = {ids:?}");

    let got: Value = client
        .get(format!("{}/v1/sessions/{}", harness.base_url, session_id))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("get")
        .json()
        .await
        .expect("get json");
    assert_eq!(got["data"]["id"], session_id);
    assert_eq!(got["data"]["status"], "active");

    let submit: Value = client
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "hello agent" }))
        .send()
        .await
        .expect("submit")
        .json()
        .await
        .expect("submit json");
    let prompt_id = submit["data"]["prompt_id"]
        .as_str()
        .expect("prompt id")
        .to_owned();
    let message_id = submit["data"]["message_id"]
        .as_str()
        .expect("prompt message id")
        .to_owned();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let final_status = loop {
        if std::time::Instant::now() > deadline {
            panic!("prompt never settled");
        }
        let poll: Value = client
            .get(format!(
                "{}/v1/sessions/{}/prompts/{}",
                harness.base_url, session_id, prompt_id
            ))
            .header("Authorization", session_bearer())
            .send()
            .await
            .expect("poll")
            .json()
            .await
            .expect("poll json");
        let status = poll["data"]["status"].as_str().unwrap_or("").to_owned();
        if matches!(status.as_str(), "completed" | "errored" | "cancelled") {
            break poll["data"].clone();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(final_status["status"], "completed");
    assert_eq!(final_status["stop_reason"], "end_turn");
    assert_eq!(final_status["message_id"], message_id);
    // A session's first prompt has no point before it to fork at.
    assert_eq!(final_status["message_id_acknowledged"], false);

    // The fake agent emits two `session/update` notifications per prompt.
    let events: Value = client
        .get(format!(
            "{}/v1/sessions/{}/events",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("events")
        .json()
        .await
        .expect("events json");
    let kinds: Vec<&str> = events["data"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert!(
        kinds.iter().filter(|k| **k == "session.update").count() >= 2,
        "expected >=2 session.update events, saw {kinds:?}"
    );
    assert!(kinds.contains(&"session.created"), "kinds = {kinds:?}");

    let close = client
        .delete(format!("{}/v1/sessions/{}", harness.base_url, session_id))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("close");
    assert_eq!(close.status(), StatusCode::OK);
    let close_body: Value = close.json().await.expect("close json");
    assert_eq!(close_body["data"]["status"], "closed");
}

/// Budget for the placebo to settle a turn; generous enough to absorb a loaded
/// CI box, short enough that a missing event fails rather than hangs.
const PROMPT_SETTLE_BUDGET: Duration = Duration::from_secs(10);
const PROMPT_SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[tokio::test]
async fn the_accepted_prompt_is_logged_as_a_user_chunk_before_the_agent_output() {
    let harness = Harness::spawn().await;
    let client = http();
    let session_id = create_session(&harness).await;
    let session: Value = client
        .get(format!("{}/v1/sessions/{}", harness.base_url, session_id))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("get session")
        .json()
        .await
        .expect("get session json");
    let agent_session_id = session["data"]["agent_session_id"]
        .as_str()
        .expect("agent session id")
        .to_owned();

    let prompt_text = "log me as a user chunk";
    let submit: Value = client
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": prompt_text }))
        .send()
        .await
        .expect("submit")
        .json()
        .await
        .expect("submit json");
    let prompt_id = submit["data"]["prompt_id"]
        .as_str()
        .expect("prompt id")
        .to_owned();
    let message_id = submit["data"]["message_id"]
        .as_str()
        .expect("prompt message id")
        .to_owned();
    await_prompt_settled(&harness, &session_id, &prompt_id).await;

    let events = session_events(&harness, &session_id).await;
    let user_chunks: Vec<&Value> = events
        .iter()
        .filter(|event| {
            event["kind"] == "session.update"
                && event["source"] == "system"
                && chunk_kind(event) == Some("user_message_chunk".to_owned())
        })
        .collect();
    assert_eq!(
        user_chunks.len(),
        1,
        "expected exactly one user chunk, saw {events:#?}"
    );
    let user_chunk = user_chunks[0];
    assert_eq!(user_chunk["level"], "info", "event = {user_chunk}");
    let payload: Value = serde_json::from_str(
        user_chunk["payload_json"]
            .as_str()
            .expect("payload_json string"),
    )
    .expect("payload json");
    assert_eq!(
        payload["sessionId"], agent_session_id,
        "payload = {payload}"
    );
    assert_eq!(payload["update"]["content"]["type"], "text");
    assert_eq!(payload["update"]["content"]["text"], prompt_text);
    assert_eq!(payload["update"]["messageId"], message_id);
    assert_eq!(
        payload["update"]["_meta"]["acpStack"]["promptId"], prompt_id,
        "payload = {payload}"
    );

    // Ordering is the point of the durable row: a transcript replayed from the
    // log must open on the user's turn, not on the agent's first chunk.
    let user_index = events
        .iter()
        .position(|event| event["id"] == user_chunk["id"])
        .expect("user chunk position");
    let first_agent_index = events
        .iter()
        .position(|event| event["kind"] == "session.update" && event["source"] == "acp")
        .expect("the placebo streamed at least one agent chunk");
    assert!(
        user_index < first_agent_index,
        "user chunk must precede agent output, events = {events:#?}"
    );

    // Replaying the log in order yields both sides of the conversation.
    let replay: Vec<(String, String)> = events
        .iter()
        .filter_map(|event| {
            let kind = chunk_kind(event)?;
            let payload: Value =
                serde_json::from_str(event["payload_json"].as_str()?).unwrap_or(Value::Null);
            let text = payload["update"]["content"]["text"].as_str()?.to_owned();
            Some((kind, text))
        })
        .collect();
    assert_eq!(
        replay.first(),
        Some(&("user_message_chunk".to_owned(), prompt_text.to_owned())),
        "replay = {replay:?}"
    );
    assert!(
        replay.iter().any(|(kind, _)| kind == "agent_message_chunk"),
        "replay = {replay:?}"
    );
}

#[tokio::test]
async fn the_next_user_chunk_lands_after_every_agent_chunk_of_the_previous_turn() {
    let harness = Harness::spawn().await;
    let client = http();
    let session_id = create_session(&harness).await;

    // Back-to-back turns: the second is submitted the moment the first settles,
    // which is when the first turn's trailing chunks are most likely still in
    // the sink's writer queue.
    for prompt_text in ["first turn", "second turn"] {
        let submit: Value = client
            .post(format!(
                "{}/v1/sessions/{}/prompt",
                harness.base_url, session_id
            ))
            .header("Authorization", session_bearer())
            .json(&json!({ "prompt": prompt_text }))
            .send()
            .await
            .expect("submit")
            .json()
            .await
            .expect("submit json");
        let prompt_id = submit["data"]["prompt_id"]
            .as_str()
            .expect("prompt id")
            .to_owned();
        await_prompt_settled(&harness, &session_id, &prompt_id).await;
    }

    // The placebo streams two agent chunks per turn, so the log reads as two
    // complete exchanges with the second user turn after the first turn's tail.
    let expected = vec![
        "user_message_chunk",
        "agent_message_chunk",
        "agent_message_chunk",
        "user_message_chunk",
        "agent_message_chunk",
        "agent_message_chunk",
    ];
    // The second turn's tail may still be in the writer queue when its prompt
    // row settles, so wait for the full count before checking the order.
    let deadline = tokio::time::Instant::now() + PROMPT_SETTLE_BUDGET;
    loop {
        let events = session_events(&harness, &session_id).await;
        let replay: Vec<String> = events
            .iter()
            .filter(|event| event["kind"] == "session.update")
            .filter_map(chunk_kind)
            .collect();
        if replay.len() >= expected.len() || tokio::time::Instant::now() >= deadline {
            assert_eq!(replay, expected, "events = {events:#?}");
            return;
        }
        tokio::time::sleep(PROMPT_SETTLE_POLL_INTERVAL).await;
    }
}

/// The `sessionUpdate` discriminator of an event whose payload is a verbatim
/// ACP `session/update` notification.
fn chunk_kind(event: &Value) -> Option<String> {
    let payload: Value = serde_json::from_str(event["payload_json"].as_str()?).ok()?;
    Some(payload["update"]["sessionUpdate"].as_str()?.to_owned())
}

async fn session_events(harness: &Harness, session_id: &str) -> Vec<Value> {
    let body: Value = http()
        .get(format!(
            "{}/v1/sessions/{}/events",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("session events")
        .json()
        .await
        .expect("session events json");
    body["data"]["events"]
        .as_array()
        .expect("events array")
        .clone()
}

async fn await_prompt_settled(harness: &Harness, session_id: &str, prompt_id: &str) {
    await_prompt_status(harness, session_id, prompt_id, "completed").await;
}

async fn await_prompt_status(harness: &Harness, session_id: &str, prompt_id: &str, status: &str) {
    let deadline = tokio::time::Instant::now() + PROMPT_SETTLE_BUDGET;
    loop {
        let poll: Value = http()
            .get(format!(
                "{}/v1/sessions/{}/prompts/{}",
                harness.base_url, session_id, prompt_id
            ))
            .header("Authorization", session_bearer())
            .send()
            .await
            .expect("poll")
            .json()
            .await
            .expect("poll json");
        if poll["data"]["status"] == status {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "prompt never reached {status}: {poll}"
        );
        tokio::time::sleep(PROMPT_SETTLE_POLL_INTERVAL).await;
    }
}

#[tokio::test]
async fn delete_session_removes_the_row_and_repeats_silently() {
    let harness = Harness::spawn().await;
    let client = http();
    let session_id = create_session(&harness).await;

    let delete = client
        .post(format!(
            "{}/v1/sessions/{}/delete",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("delete");
    assert_eq!(delete.status(), StatusCode::OK);
    let delete_body: Value = delete.json().await.expect("delete json");
    assert_eq!(delete_body["data"]["session_id"], session_id.as_str());
    assert_eq!(delete_body["data"]["deleted"], true);

    // Every per-session route answers a tombstoned id with 410.
    for path in ["", "/events", "/snapshot", "/commands", "/config-options"] {
        let response = client
            .get(format!(
                "{}/v1/sessions/{}{path}",
                harness.base_url, session_id
            ))
            .header("Authorization", session_bearer())
            .send()
            .await
            .expect("get");
        assert_eq!(response.status(), StatusCode::GONE, "GET {path}");
        let body: Value = response.json().await.expect("gone json");
        assert_eq!(body["error"]["code"], "session.deleted", "GET {path}");
    }
    let prompt = client
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "hello" }))
        .send()
        .await
        .expect("prompt");
    assert_eq!(prompt.status(), StatusCode::GONE);
    let never = client
        .get(format!(
            "{}/v1/sessions/sess_never_existed",
            harness.base_url
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("get unknown");
    assert_eq!(never.status(), StatusCode::NOT_FOUND);

    let feed: Value = client
        .get(format!("{}/v1/sessions/-/changes", harness.base_url))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("feed")
        .json()
        .await
        .expect("feed json");
    let tombstone = feed["data"]["changes"]
        .as_array()
        .expect("changes")
        .iter()
        .find(|change| change["session_id"] == session_id.as_str())
        .expect("the deletion is on the feed");
    assert_eq!(tombstone["deleted"], true);
    assert_eq!(tombstone["change_seq"], feed["data"]["head"]);

    // Repeats and unknown ids succeed silently per ACP session/delete.
    let repeat = client
        .post(format!(
            "{}/v1/sessions/{}/delete",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("repeat delete");
    assert_eq!(repeat.status(), StatusCode::OK);
    let repeat_body: Value = repeat.json().await.expect("repeat json");
    assert_eq!(repeat_body["data"]["deleted"], false);
}

async fn delete_session_body(harness: &Harness, session_id: &str) -> Value {
    let delete = http()
        .post(format!(
            "{}/v1/sessions/{session_id}/delete",
            harness.base_url
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("delete");
    assert_eq!(delete.status(), StatusCode::OK);
    delete.json().await.expect("delete json")
}

#[tokio::test]
async fn delete_session_without_the_agent_capability_wipes_the_row_and_keeps_it_pending() {
    let harness = Harness::spawn_with(|config| {
        config.agent.args.push("--no-cap-delete-session".to_owned());
    })
    .await;
    let session_id = create_session(&harness).await;
    let permission_id = append_pending_acp_permission(&harness, &session_id).await;

    let body = delete_session_body(&harness, &session_id).await;
    assert_eq!(body["data"]["deleted"], true);
    let (row, permission, pending) = harness
        .state
        .read(move |store| {
            Ok((
                store.get_session(&session_id)?,
                store.get_permission_request(&permission_id)?,
                store.pending_session_deletes("placebo")?,
            ))
        })
        .await
        .expect("session, permission and pending delete lookup");
    assert!(row.is_none());
    assert_eq!(permission.expect("permission exists").status, "cancelled");
    assert!(matches!(pending.as_slice(), [(_, 0)]), "{pending:?}");
}

#[tokio::test]
async fn deleting_a_session_while_its_agent_is_stopped_sends_the_delete_on_the_next_sync() {
    assert_stopped_delete_is_sent_on_the_next_sync(Harness::spawn().await).await;
}

#[tokio::test]
async fn an_agent_without_session_list_still_receives_pending_deletes() {
    let harness = Harness::spawn_with(|config| {
        config.agent.args.push("--no-cap-list-session".to_owned());
    })
    .await;
    assert_stopped_delete_is_sent_on_the_next_sync(harness).await;
}

async fn assert_stopped_delete_is_sent_on_the_next_sync(harness: Harness) {
    let session_id = create_session(&harness).await;
    let lookup_id = session_id.clone();
    let agent_session_id = harness
        .state
        .read(move |store| store.get_session(&lookup_id))
        .await
        .expect("session lookup")
        .expect("session exists")
        .agent_session_id;
    harness.stop_agent().await;

    let body = delete_session_body(&harness, &session_id).await;
    assert_eq!(body["data"]["deleted"], true);
    harness.start_agent().await;
    // A forced sync starts after any in-flight one, so the pending delete has been sent.
    let listed = http()
        .get(format!("{}/v1/sessions?sync=true", harness.base_url))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("list sessions");
    assert_eq!(listed.status(), StatusCode::OK);

    let (row, relisted, pending) = harness
        .state
        .read(move |store| {
            Ok((
                store.get_session(&session_id)?,
                store.get_session_by_target_agent_session_id("placebo", &agent_session_id)?,
                store.pending_session_deletes("placebo")?,
            ))
        })
        .await
        .expect("session and pending delete lookup");
    assert!(row.is_none());
    assert!(relisted.is_none());
    assert!(pending.is_empty(), "{pending:?}");
}

#[tokio::test]
async fn a_session_another_agent_owns_is_deleted_and_kept_pending_for_its_owner() {
    let harness = Harness::spawn().await;
    let record = NewSessionRecord {
        id: "sess_other_agent".to_owned(),
        agent_id: "opencode".to_owned(),
        cwd: harness.workspace_root.to_string_lossy().into_owned(),
        title: None,
        metadata_json: "{}".to_owned(),
    };
    harness
        .state
        .write(move |store| {
            store.insert_session_for_target("placebo", "opencode-session".to_owned(), record)
        })
        .await
        .expect("session inserted");

    let body = delete_session_body(&harness, "sess_other_agent").await;
    assert_eq!(body["data"]["deleted"], true);
    let (row, pending) = harness
        .state
        .read(|store| {
            Ok((
                store.get_session("sess_other_agent")?,
                store.pending_session_deletes("opencode")?,
            ))
        })
        .await
        .expect("session and pending delete lookup");
    assert!(row.is_none());
    assert_eq!(pending, vec![("opencode-session".to_owned(), 0)]);
}

async fn append_pending_acp_permission(harness: &Harness, session_id: &str) -> String {
    let session_id = session_id.to_owned();
    harness
        .state
        .write(move |store| {
            store.append_permission_request(NewPermissionRequest {
                source: "acp",
                requester: None,
                subject_id: Some(&session_id),
                detail_json: "{}",
                expires_at: None,
            })
        })
        .await
        .expect("pending permission")
        .id
}

#[tokio::test]
async fn deleting_a_session_settles_its_pending_permission_without_leaving_events() {
    let harness = Harness::spawn().await;
    let session_id = create_session(&harness).await;
    let permission_id = append_pending_acp_permission(&harness, &session_id).await;

    let delete = http()
        .post(format!(
            "{}/v1/sessions/{}/delete",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("delete");
    assert_eq!(delete.status(), StatusCode::OK);

    let (permission, events) = harness
        .state
        .read(move |store| {
            let permission = store.get_permission_request(&permission_id)?;
            let events = store.query_events(acp_stack::state::EventFilter {
                limit: 100,
                session_id: Some(&session_id),
                ..acp_stack::state::EventFilter::default()
            })?;
            Ok((permission, events))
        })
        .await
        .expect("permission lookup and session events");
    let permission = permission.expect("the permission row outlives the session");
    assert_eq!(permission.status, "cancelled");
    // The cancellation's decision event landed in the log the delete removed.
    assert!(events.is_empty(), "{events:?}");
}

#[tokio::test]
async fn fork_session_records_parent_lineage() {
    let harness = Harness::spawn().await;
    let client = http();
    let session_id = create_session(&harness).await;

    let forked: Value = client
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("fork")
        .json()
        .await
        .expect("fork json");
    let child_id = forked["data"]["id"].as_str().expect("child id").to_owned();

    let child = harness
        .state
        .read(move |store| store.get_session(&child_id))
        .await
        .expect("child lookup")
        .expect("child exists");
    let metadata: Value = serde_json::from_str(&child.metadata_json).expect("metadata json");
    assert_eq!(metadata["fork"]["parent_session_id"], session_id);
    assert_eq!(metadata["fork"]["strategy"], "acp_native");
    assert!(metadata["fork"]["message_id"].is_null());
    assert!(metadata["fork"].get("instructions_delivered").is_none());
    assert!(metadata["fork"].get("trimmed").is_none());
}

/// Forks `session_id` with `body`, answering the child's id and parsed metadata.
async fn fork_with(harness: &Harness, session_id: &str, body: Value) -> (String, Value) {
    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&body)
        .send()
        .await
        .expect("fork");
    assert_eq!(response.status(), StatusCode::OK);
    let forked: Value = response.json().await.expect("fork json");
    let metadata =
        serde_json::from_str(forked["data"]["metadata_json"].as_str().expect("metadata"))
            .expect("metadata json");
    let child_id = forked["data"]["id"].as_str().expect("child id").to_owned();
    (child_id, metadata)
}

#[tokio::test]
async fn a_fork_trim_an_agent_does_not_advertise_is_skipped_without_failing_the_fork() {
    let harness = Harness::spawn().await;
    let session_id = create_session(&harness).await;

    let (child_id, metadata) = fork_with(&harness, &session_id, json!({ "trim": true })).await;

    assert_eq!(metadata["fork"]["trimmed"], false);
    let skipped = event_payloads(&harness, &child_id, "session.fork.trim_skipped").await;
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert_eq!(skipped[0]["capability"], "_meta.acpStack.forkTrim");
}

/// A trim changes only the context the adapter gives its agent, so a trimmed child's
/// durable record is the one a plain fork of the same parent gets.
#[tokio::test]
async fn a_trimmed_fork_inherits_the_record_a_plain_fork_does() {
    let record = tempfile::tempdir().expect("record dir");
    let record_path = record.path().join("forks.jsonl");
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--cap-fork-trim".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    submit_and_settle_ids(&harness, &session_id, "first turn").await;
    submit_and_settle_ids(&harness, &session_id, "second turn").await;
    log_after_turns(&harness, &session_id, 2).await;

    let (plain_id, plain) = fork_with(&harness, &session_id, json!({})).await;
    let (trimmed_id, trimmed) = fork_with(&harness, &session_id, json!({ "trim": true })).await;

    assert_eq!(
        recorded_forks(&record_path),
        [
            fork_keys(None, None),
            json!({ "cursorId": null, "airMessageId": null, "acpStack": { "forkTrim": true } }),
        ]
    );
    assert!(plain["fork"].get("trimmed").is_none());
    assert_eq!(trimmed["fork"]["trimmed"], true);
    assert_eq!(
        trimmed["fork"]["inherited_event_seq"],
        plain["fork"]["inherited_event_seq"]
    );
    let plain_rows = inherited_rows(&session_events(&harness, &plain_id).await);
    assert!(!plain_rows.is_empty());
    assert_eq!(
        inherited_rows(&session_events(&harness, &trimmed_id).await),
        plain_rows
    );
    assert_eq!(
        common::sessions::prompt_count_for_session(&harness, &trimmed_id).await,
        common::sessions::prompt_count_for_session(&harness, &plain_id).await
    );
    assert!(
        event_payloads(&harness, &trimmed_id, "session.fork.trim_skipped")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn fork_instructions_an_agent_does_not_advertise_are_skipped_without_failing_the_fork() {
    let harness = Harness::spawn().await;
    let session_id = create_session(&harness).await;
    let instructions = "This is a side session. Read, search and answer by default.";

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "instructions": instructions }))
        .send()
        .await
        .expect("fork");
    assert_eq!(response.status(), StatusCode::OK);
    let forked: Value = response.json().await.expect("fork json");
    let child_id = forked["data"]["id"].as_str().expect("child id").to_owned();

    let metadata: Value =
        serde_json::from_str(forked["data"]["metadata_json"].as_str().expect("metadata"))
            .expect("metadata json");
    assert_eq!(metadata["fork"]["instructions_delivered"], false);
    let skipped = event_payloads(&harness, &child_id, "session.fork.instructions_skipped").await;
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert_eq!(skipped[0]["capability"], "_meta.acpStack.forkInstructions");
    let log = session_events(&harness, &child_id).await;
    assert!(
        log.iter()
            .all(|event| !event.to_string().contains(instructions)),
        "{log:#?}"
    );
}

#[tokio::test]
async fn a_fork_answers_the_config_options_its_agent_advertised() {
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--config-option-select".to_owned(),
            "persona=default:default,researcher".to_owned(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    let child_id = fork_at(&harness, &session_id, None).await;

    let body: Value = http()
        .get(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, child_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("get config options")
        .json()
        .await
        .expect("json");
    let options = body["data"]["config_options"]
        .as_array()
        .expect("options array");
    assert_eq!(options.len(), 1, "{body}");
    assert_eq!(options[0]["id"], "persona");
    assert_eq!(options[0]["current_value"], "default");
    assert!(body["data"]["updated_at"].is_string(), "{body}");
}

#[tokio::test]
async fn a_fork_whose_agent_advertises_no_config_options_keeps_its_parents() {
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--config-option-select".to_owned(),
            "persona=default:default,researcher".to_owned(),
            "--fork-omits-config-options".to_owned(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    let set = http()
        .post(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "config_id": "persona", "value": "researcher" }))
        .send()
        .await
        .expect("set config option");
    assert_eq!(set.status(), StatusCode::OK);
    let child_id = fork_at(&harness, &session_id, None).await;

    let body: Value = http()
        .get(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, child_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("get config options")
        .json()
        .await
        .expect("json");
    let options = body["data"]["config_options"]
        .as_array()
        .expect("options array");
    assert_eq!(options.len(), 1, "{body}");
    assert_eq!(options[0]["id"], "persona");
    assert_eq!(options[0]["current_value"], "researcher", "{body}");
}

/// `session.update` rows the placebo leaves per turn: the user chunk and its
/// two agent chunks.
const PLACEBO_CONVERSATION_ROWS_PER_TURN: usize = 3;

/// A session's log once every `session.update` row of its `turns` settled
/// turns is durable; the last turn's tail can trail its prompt row.
async fn log_after_turns(harness: &Harness, session_id: &str, turns: usize) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + PROMPT_SETTLE_BUDGET;
    loop {
        let events = session_events(harness, session_id).await;
        let rows = events
            .iter()
            .filter(|event| event["kind"] == "session.update")
            .count();
        if rows >= turns * PLACEBO_CONVERSATION_ROWS_PER_TURN {
            return events;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{turns} turns never became durable: {events:#?}"
        );
        tokio::time::sleep(PROMPT_SETTLE_POLL_INTERVAL).await;
    }
}

async fn fork_at(harness: &Harness, session_id: &str, message_id: Option<&str>) -> String {
    let body = match message_id {
        Some(message_id) => json!({ "message_id": message_id }),
        None => json!({}),
    };
    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&body)
        .send()
        .await
        .expect("fork");
    assert_eq!(response.status(), StatusCode::OK);
    let forked: Value = response.json().await.expect("fork json");
    forked["data"]["id"].as_str().expect("child id").to_owned()
}

/// What a fork copy keeps of its original: everything but the row id.
fn row_projection(event: &Value) -> (Value, Value, Value, Value) {
    (
        event["created_at"].clone(),
        event["kind"].clone(),
        event["source"].clone(),
        event["payload_json"].clone(),
    )
}

/// The conversation kinds a placebo turn writes: its chunks, then its settle row.
fn conversation(events: &[Value]) -> Vec<(Value, Value, Value, Value)> {
    events
        .iter()
        .filter(|event| event["kind"] == "session.update" || event["kind"] == "prompt.settled")
        .map(row_projection)
        .collect()
}

/// The rows a fork child's log holds before its own `session.forked` row.
fn inherited_rows(child_events: &[Value]) -> Vec<(Value, Value, Value, Value)> {
    let forked_at = child_events
        .iter()
        .position(|event| event["kind"] == "session.forked")
        .expect("the child records its fork");
    child_events[..forked_at]
        .iter()
        .map(row_projection)
        .collect()
}

/// Position of the named prompt's user chunk, where a breakpoint fork cuts.
fn user_chunk_position(events: &[Value], prompt_id: &str) -> usize {
    events
        .iter()
        .position(|event| {
            chunk_kind(event).as_deref() == Some("user_message_chunk")
                && serde_json::from_str::<Value>(event["payload_json"].as_str().unwrap_or(""))
                    .map(|payload| payload["update"]["_meta"]["acpStack"]["promptId"] == prompt_id)
                    .unwrap_or(false)
        })
        .expect("the prompt's user chunk is logged")
}

#[tokio::test]
async fn a_head_fork_carries_the_parent_conversation_before_its_fork_marker() {
    let home = tempfile::tempdir().expect("home");
    let harness = Harness::spawn_air(&home, |_| {}).await;
    let session_id = create_session(&harness).await;
    let (_, first_message_id) = submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (_, second_message_id) = submit_and_settle_ids(&harness, &session_id, "second turn").await;
    let parent_events = log_after_turns(&harness, &session_id, 2).await;

    let child_id = fork_at(&harness, &session_id, None).await;

    // The child replays as the whole conversation, then its own fork marker;
    // the parent's lifecycle rows stay with the parent.
    let child_events = session_events(&harness, &child_id).await;
    assert_eq!(
        inherited_rows(&child_events),
        conversation(&parent_events),
        "child = {child_events:#?}"
    );
    let inherited_prompts = harness
        .state
        .read(move |store| {
            [first_message_id, second_message_id]
                .iter()
                .map(|message_id| store.get_prompt_by_message_id(&child_id, message_id))
                .collect::<acp_stack::error::Result<Vec<_>>>()
        })
        .await
        .expect("child prompt lookup");
    for inherited in inherited_prompts {
        let inherited = inherited.expect("the child holds the parent's prompt");
        assert!(inherited.message_id_acknowledged);
        assert_eq!(inherited.status, "completed");
    }
}

#[tokio::test]
async fn a_breakpoint_fork_carries_the_parent_conversation_strictly_before_the_named_prompt() {
    let home = tempfile::tempdir().expect("home");
    let harness = Harness::spawn_air(&home, |_| {}).await;
    let session_id = create_session(&harness).await;
    let (_, first_message_id) = submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (second_prompt_id, second_message_id) =
        submit_and_settle_ids(&harness, &session_id, "second turn").await;
    let (_, third_message_id) = submit_and_settle_ids(&harness, &session_id, "third turn").await;
    let parent_events = log_after_turns(&harness, &session_id, 3).await;

    let child_id = fork_at(&harness, &session_id, Some(&second_message_id)).await;

    let cut = user_chunk_position(&parent_events, &second_prompt_id);
    let expected = conversation(&parent_events[..cut]);
    assert_eq!(expected.len(), PLACEBO_CONVERSATION_ROWS_PER_TURN + 1);
    let child_events = session_events(&harness, &child_id).await;
    assert_eq!(
        inherited_rows(&child_events),
        expected,
        "child = {child_events:#?}"
    );
    let (first_inherited, later_inherited) = harness
        .state
        .read(move |store| {
            let first_inherited = store.get_prompt_by_message_id(&child_id, &first_message_id)?;
            let later_inherited = [second_message_id, third_message_id]
                .iter()
                .map(|message_id| store.get_prompt_by_message_id(&child_id, message_id))
                .collect::<acp_stack::error::Result<Vec<_>>>()?;
            Ok((first_inherited, later_inherited))
        })
        .await
        .expect("child prompt lookup");
    assert!(first_inherited.is_some());
    for inherited in later_inherited {
        assert!(
            inherited.is_none(),
            "the named prompt and everything after it stay with the parent"
        );
    }
}

#[tokio::test]
async fn a_fork_of_a_fork_resolves_inherited_prompts_ahead_of_its_own() {
    let home = tempfile::tempdir().expect("home");
    let harness = Harness::spawn_air(&home, |_| {}).await;
    let session_id = create_session(&harness).await;
    let (_, first_message_id) = submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (second_prompt_id, second_message_id) =
        submit_and_settle_ids(&harness, &session_id, "second turn").await;
    let parent_events = log_after_turns(&harness, &session_id, 2).await;
    let child_id = fork_at(&harness, &session_id, None).await;

    let (third_prompt_id, third_message_id) =
        submit_and_settle_ids(&harness, &child_id, "third turn").await;
    let child_events = log_after_turns(&harness, &child_id, 3).await;
    {
        let child_id = child_id.clone();
        let second_message_id = second_message_id.clone();
        let third_prompt_id = third_prompt_id.clone();
        let (second_inherited, preceding) = harness
            .state
            .read(move |store| {
                let second_inherited =
                    store.get_prompt_by_message_id(&child_id, &second_message_id)?;
                let preceding = store.preceding_prompt(&child_id, &third_prompt_id)?;
                Ok((second_inherited, preceding))
            })
            .await
            .expect("child prompt and preceding lookup");
        let second_inherited = second_inherited.expect("second prompt inherited");
        let preceding = preceding.expect("an inherited prompt precedes the child's own");
        assert_eq!(preceding.id, second_inherited.id);
    }

    // A breakpoint at an inherited prompt resolves on the child exactly as it
    // would on the parent.
    let at_inherited = fork_at(&harness, &child_id, Some(&second_message_id)).await;
    let cut = user_chunk_position(&parent_events, &second_prompt_id);
    assert_eq!(
        inherited_rows(&session_events(&harness, &at_inherited).await),
        conversation(&parent_events[..cut])
    );
    let (first_inherited, second_inherited) = harness
        .state
        .read(move |store| {
            let first_inherited =
                store.get_prompt_by_message_id(&at_inherited, &first_message_id)?;
            let second_inherited =
                store.get_prompt_by_message_id(&at_inherited, &second_message_id)?;
            Ok((first_inherited, second_inherited))
        })
        .await
        .expect("prompt lookup");
    assert!(first_inherited.is_some());
    assert!(second_inherited.is_none());

    // A breakpoint at the child's own prompt holds every inherited turn.
    let at_own = fork_at(&harness, &child_id, Some(&third_message_id)).await;
    let cut = user_chunk_position(&child_events, &third_prompt_id);
    assert_eq!(
        inherited_rows(&session_events(&harness, &at_own).await),
        conversation(&child_events[..cut])
    );
    assert_eq!(
        conversation(&child_events[..cut]),
        conversation(&parent_events)
    );
}

/// Submit a prompt and return `(prompt_id, message_id)` once its row settles.
async fn submit_and_settle_ids(
    harness: &Harness,
    session_id: &str,
    text: &str,
) -> (String, String) {
    let response = submit_prompt_response(harness, session_id, text).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("prompt json");
    let prompt_id = body["data"]["prompt_id"]
        .as_str()
        .expect("prompt id")
        .to_owned();
    let message_id = body["data"]["message_id"]
        .as_str()
        .expect("message id")
        .to_owned();
    await_prompt_settled(harness, session_id, &prompt_id).await;
    (prompt_id, message_id)
}

/// Whole chain: the adapter stamps its own id on the chunks of a turn, the
/// settled turn records it as the anchor, and a fork at the next prompt is
/// translated into that anchor for an AIR adapter.
#[tokio::test]
async fn fork_at_an_air_adapter_names_the_preceding_turns_anchor() {
    const TURN_ANCHOR: &str = "msg_placebo_turn";

    let home = tempfile::tempdir().expect("home");
    write_air_registry_override(home.path());
    let harness = Harness::spawn_with_and_home(
        |config| {
            config.agent.args.extend([
                "--agent-message-id".to_owned(),
                TURN_ANCHOR.to_owned(),
                "--expect-air-fork-message-id".to_owned(),
                TURN_ANCHOR.to_owned(),
            ]);
        },
        home.path().to_path_buf(),
    )
    .await;
    let client = http();

    let reported: Value = client
        .get(format!("{}/v1/agent/capabilities", harness.base_url))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("capabilities")
        .json()
        .await
        .expect("capabilities json");
    assert_eq!(
        reported["data"]["capabilities"]["fork_point"],
        "jetbrains-air"
    );

    let session_id = create_session(&harness).await;

    let (_, first_message_id) = submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (second_prompt_id, second_message_id) =
        submit_and_settle_ids(&harness, &session_id, "second turn").await;
    {
        let session_id = session_id.clone();
        let (first, preceding) = harness
            .state
            .read(move |store| {
                let first = store.get_prompt_by_message_id(&session_id, &first_message_id)?;
                let preceding = store.preceding_prompt(&session_id, &second_prompt_id)?;
                Ok((first, preceding))
            })
            .await
            .expect("first prompt and preceding lookup");
        let first = first.expect("first prompt exists");
        // A settled turn is the acknowledgement on this dialect.
        assert!(first.message_id_acknowledged);
        let preceding = preceding.expect("the first turn precedes the second");
        assert_eq!(preceding.id, first.id);
        assert_eq!(preceding.agent_message_id.as_deref(), Some(TURN_ANCHOR));
    }

    // Cutting at the second prompt must name the first turn's anchor, because
    // this adapter keeps the point it is given. The placebo rejects any other
    // id through `--expect-air-fork-message-id`.
    let response = client
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "message_id": second_message_id }))
        .send()
        .await
        .expect("fork");
    assert_eq!(response.status(), StatusCode::OK);
    let forked: Value = response.json().await.expect("fork json");
    let child_id = forked["data"]["id"].as_str().expect("child id").to_owned();

    let child = harness
        .state
        .read(move |store| store.get_session(&child_id))
        .await
        .expect("child lookup")
        .expect("child exists");
    let metadata: Value = serde_json::from_str(&child.metadata_json).expect("metadata json");
    // The public contract still names the acp-stack prompt message id; the
    // translation is internal.
    assert_eq!(metadata["fork"]["message_id"], second_message_id);
}

/// The fork point keys of each `session/fork` the placebo received, in order.
fn recorded_forks(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .expect("fork record")
        .lines()
        .map(|line| serde_json::from_str(line).expect("fork record line"))
        .collect()
}

fn fork_keys(cursor_id: Option<&str>, air_message_id: Option<&str>) -> Value {
    json!({ "cursorId": cursor_id, "airMessageId": air_message_id })
}

async fn prompt_cursor_ids(harness: &Harness, prompt_ids: &[String]) -> Vec<Option<String>> {
    let prompt_ids = prompt_ids.to_vec();
    harness
        .state
        .read(move |store| {
            prompt_ids
                .iter()
                .map(|prompt_id| store.prompt_cursor_id(prompt_id))
                .collect()
        })
        .await
        .expect("prompt cursor lookup")
}

/// What the placebo stamps on every agent message chunk, so its cursors can be anchored.
const TURN_MESSAGE_ID: &str = "msg_placebo_turn";

#[tokio::test]
async fn a_breakpoint_fork_names_the_cursor_the_agent_announced_for_the_prompt() {
    let record = tempfile::tempdir().expect("record dir");
    let record_path = record.path().join("forks.jsonl");
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--agent-message-id".to_owned(),
            TURN_MESSAGE_ID.to_owned(),
            "--announce-fork-cursors".to_owned(),
            "--cursorless-prompt".to_owned(),
            "3".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    let (first_prompt_id, _) = submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (second_prompt_id, second_message_id) =
        submit_and_settle_ids(&harness, &session_id, "second turn").await;
    let (third_prompt_id, third_message_id) =
        submit_and_settle_ids(&harness, &session_id, "third turn").await;

    // The third prompt got no cursor, and must not inherit the second's.
    assert_eq!(
        prompt_cursor_ids(
            &harness,
            &[first_prompt_id, second_prompt_id, third_prompt_id]
        )
        .await,
        [None, Some("cursor_prompt_2".to_owned()), None]
    );

    fork_at(&harness, &session_id, Some(&second_message_id)).await;
    assert_eq!(
        recorded_forks(&record_path),
        [fork_keys(Some("cursor_prompt_2"), None)]
    );

    // With no cursor and no declared dialect, nothing names the point to the agent.
    let refused = http()
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "message_id": third_message_id }))
        .send()
        .await
        .expect("fork");
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(recorded_forks(&record_path).len(), 1);
}

/// pi-acp announces a prompt's cursor once the turn's output is out, just before it
/// answers the prompt. Without a `fork_keeps_cursors` declaration or a dialect, a fork's
/// inherited prompts cannot be named.
#[tokio::test]
async fn a_cursor_announced_as_the_turn_settles_names_its_prompt() {
    let record = tempfile::tempdir().expect("record dir");
    let record_path = record.path().join("forks.jsonl");
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--agent-message-id".to_owned(),
            TURN_MESSAGE_ID.to_owned(),
            "--announce-fork-cursors".to_owned(),
            "--fork-cursors-at-settle".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    let (first_prompt_id, _) = submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (second_prompt_id, second_message_id) =
        submit_and_settle_ids(&harness, &session_id, "second turn").await;
    let (third_prompt_id, third_message_id) =
        submit_and_settle_ids(&harness, &session_id, "third turn").await;
    assert_eq!(
        prompt_cursor_ids(
            &harness,
            &[first_prompt_id, second_prompt_id, third_prompt_id]
        )
        .await,
        [
            None,
            Some("cursor_prompt_2".to_owned()),
            Some("cursor_prompt_3".to_owned())
        ]
    );

    let child_id = fork_at(&harness, &session_id, Some(&third_message_id)).await;
    assert_eq!(
        recorded_forks(&record_path),
        [fork_keys(Some("cursor_prompt_3"), None)]
    );

    let inherited = {
        let child_id = child_id.clone();
        let second_message_id = second_message_id.clone();
        harness
            .state
            .read(move |store| store.get_prompt_by_message_id(&child_id, &second_message_id))
            .await
            .expect("inherited prompt lookup")
            .expect("the child inherits the second prompt")
    };
    assert!(!inherited.message_id_acknowledged);
    let refused = http()
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, child_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "message_id": second_message_id }))
        .send()
        .await
        .expect("fork");
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
}

/// Cursors belong to the session that announced them, so a forked child's inherited
/// prompts have none and fork at the AIR point.
#[tokio::test]
async fn an_inherited_prompt_forks_at_the_air_point() {
    let home = tempfile::tempdir().expect("home");
    let record_path = home.path().join("forks.jsonl");
    let harness = Harness::spawn_air(&home, |config| {
        config.agent.args.extend([
            "--announce-fork-cursors".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (_, second_message_id) = submit_and_settle_ids(&harness, &session_id, "second turn").await;

    let child_id = fork_at(&harness, &session_id, None).await;
    fork_at(&harness, &child_id, Some(&second_message_id)).await;
    assert_eq!(
        recorded_forks(&record_path),
        [
            fork_keys(None, None),
            fork_keys(None, Some(AIR_TURN_ANCHOR))
        ]
    );
}

/// An adapter declaring `fork_keeps_cursors` is named an inherited prompt by the
/// cursor its parent recorded, through any depth of forks.
#[tokio::test]
async fn an_inherited_prompt_forks_at_its_kept_cursor() {
    let home = tempfile::tempdir().expect("home");
    let record_path = home.path().join("forks.jsonl");
    write_adapter_registry_override(home.path(), "fork_keeps_cursors = true");
    let harness = Harness::spawn_with_and_home(
        |config| {
            config.agent.args.extend([
                "--agent-message-id".to_owned(),
                TURN_MESSAGE_ID.to_owned(),
                "--announce-fork-cursors".to_owned(),
                "--fork-record".to_owned(),
                record_path.display().to_string(),
            ]);
        },
        home.path().to_path_buf(),
    )
    .await;
    let session_id = create_session(&harness).await;
    submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (_, second_message_id) = submit_and_settle_ids(&harness, &session_id, "second turn").await;
    let (_, third_message_id) = submit_and_settle_ids(&harness, &session_id, "third turn").await;

    let child_id = fork_at(&harness, &session_id, None).await;
    let grandchild_id = fork_at(&harness, &child_id, Some(&third_message_id)).await;
    fork_at(&harness, &grandchild_id, Some(&second_message_id)).await;
    assert_eq!(
        recorded_forks(&record_path),
        [
            fork_keys(None, None),
            fork_keys(Some("cursor_prompt_3"), None),
            fork_keys(Some("cursor_prompt_2"), None),
        ]
    );
}

/// An adapter advertising `forkThroughCursor` is told where a head fork's copied log ends,
/// so a turn settling while the fork is outstanding stays out of the child's context too.
#[tokio::test]
async fn a_head_fork_keeps_through_the_cursor_of_its_held_prompt() {
    let record = tempfile::tempdir().expect("record dir");
    let record_path = record.path().join("forks.jsonl");
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--response-cursor-ids".to_owned(),
            "--cap-fork-through-cursor".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (_, second_message_id) = submit_and_settle_ids(&harness, &session_id, "second turn").await;

    fork_at(&harness, &session_id, None).await;
    fork_at(&harness, &session_id, Some(&second_message_id)).await;
    assert_eq!(
        recorded_forks(&record_path),
        [
            json!({
                "cursorId": null,
                "airMessageId": null,
                "acpStack": { "forkThroughCursorId": "cursor_prompt_2" },
            }),
            fork_keys(Some("cursor_prompt_2"), None),
        ]
    );
}

/// A held prompt without a cursor leaves the cut to the adapter, rather than naming an
/// older prompt's cursor.
#[tokio::test]
async fn a_head_fork_whose_held_prompt_has_no_cursor_names_none() {
    let record = tempfile::tempdir().expect("record dir");
    let record_path = record.path().join("forks.jsonl");
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--agent-message-id".to_owned(),
            TURN_MESSAGE_ID.to_owned(),
            "--announce-fork-cursors".to_owned(),
            "--cursorless-prompt".to_owned(),
            "3".to_owned(),
            "--cap-fork-through-cursor".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    submit_and_settle_ids(&harness, &session_id, "first turn").await;
    submit_and_settle_ids(&harness, &session_id, "second turn").await;
    submit_and_settle_ids(&harness, &session_id, "third turn").await;

    fork_at(&harness, &session_id, None).await;
    assert_eq!(recorded_forks(&record_path), [fork_keys(None, None)]);
}

/// A cursor id the agent returns on its `session/prompt` response needs no anchor, so a
/// session's first prompt and the first prompt after a re-attach are breakpoints.
#[tokio::test]
async fn a_cursor_returned_on_the_prompt_response_names_its_prompt() {
    let record = tempfile::tempdir().expect("record dir");
    let record_path = record.path().join("forks.jsonl");
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--response-cursor-ids".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    let (first_prompt_id, first_message_id) =
        submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let resumed = http()
        .post(format!(
            "{}/v1/sessions/{}/resume",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("resume");
    assert_eq!(resumed.status(), StatusCode::OK);
    let (second_prompt_id, second_message_id) =
        submit_and_settle_ids(&harness, &session_id, "turn after resume").await;
    assert_eq!(
        prompt_cursor_ids(&harness, &[first_prompt_id, second_prompt_id]).await,
        [
            Some("cursor_prompt_1".to_owned()),
            Some("cursor_prompt_2".to_owned())
        ]
    );
    let first = {
        let session_id = session_id.clone();
        harness
            .state
            .read(move |store| store.get_prompt_by_message_id(&session_id, &first_message_id))
            .await
            .expect("first prompt lookup")
            .expect("first prompt exists")
    };
    assert!(first.message_id_acknowledged);

    fork_at(&harness, &session_id, Some(&second_message_id)).await;
    assert_eq!(
        recorded_forks(&record_path),
        [fork_keys(Some("cursor_prompt_2"), None)]
    );
}

#[tokio::test]
async fn a_rejected_cursor_is_retried_at_the_air_point_and_dropped() {
    let home = tempfile::tempdir().expect("home");
    let record_path = home.path().join("forks.jsonl");
    let harness = Harness::spawn_air(&home, |config| {
        config.agent.args.extend([
            "--announce-fork-cursors".to_owned(),
            "--reject-fork-cursors".to_owned(),
            "--fork-record".to_owned(),
            record_path.display().to_string(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    submit_and_settle_ids(&harness, &session_id, "first turn").await;
    let (second_prompt_id, second_message_id) =
        submit_and_settle_ids(&harness, &session_id, "second turn").await;

    fork_at(&harness, &session_id, Some(&second_message_id)).await;
    assert_eq!(
        recorded_forks(&record_path),
        [
            fork_keys(Some("cursor_prompt_2"), None),
            fork_keys(None, Some(AIR_TURN_ANCHOR)),
        ]
    );
    assert_eq!(
        prompt_cursor_ids(&harness, &[second_prompt_id]).await,
        [None]
    );
}

/// A turn that emits stamped chunks and then fails leaves no anchor, so the
/// next turn cannot inherit its last chunk id.
#[tokio::test]
async fn a_failed_turn_records_no_anchor() {
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--agent-message-id".to_owned(),
            "msg_failed_turn".to_owned(),
            "--prompt-inference-error-after-update".to_owned(),
            "upstream returned 503 Service Unavailable".to_owned(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;

    let response = submit_prompt_response(&harness, &session_id, "doomed turn").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("prompt json");
    let prompt_id = body["data"]["prompt_id"]
        .as_str()
        .expect("prompt id")
        .to_owned();
    await_prompt_status(&harness, &session_id, &prompt_id, "errored").await;

    // Any id that sorts after the failed prompt's id makes it the preceding row.
    let later_prompt_id = format!("{prompt_id}~");
    let preceding = harness
        .state
        .read(move |store| store.preceding_prompt(&session_id, &later_prompt_id))
        .await
        .expect("preceding lookup")
        .expect("the failed prompt exists");
    assert_eq!(preceding.id, prompt_id);
    assert_eq!(preceding.agent_message_id, None);
}

#[tokio::test]
async fn fork_at_the_first_prompt_is_refused_for_an_air_adapter() {
    const FIRST_MESSAGE_ID: &str = "00000000-0000-4000-8000-00000000000c";

    let home = tempfile::tempdir().expect("home");
    write_air_registry_override(home.path());
    let harness = Harness::spawn_with_and_home(|_| {}, home.path().to_path_buf()).await;
    let client = http();
    let session_id = create_session(&harness).await;

    let seeded_session_id = session_id.clone();
    harness
        .state
        .write(move |store| {
            store.insert_prompt_with_message_id(
                NewPromptRecord {
                    id: "prm_air_only".to_owned(),
                    session_id: seeded_session_id,
                    prompt_json: r#"[{"type":"text","text":"first turn"}]"#.to_owned(),
                },
                Some(FIRST_MESSAGE_ID.to_owned()),
            )?;
            store.acknowledge_prompt_message_id("prm_air_only", FIRST_MESSAGE_ID)
        })
        .await
        .expect("prompt inserted and acknowledged");

    let response = client
        .post(format!(
            "{}/v1/sessions/{}/fork",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "message_id": FIRST_MESSAGE_ID }))
        .send()
        .await
        .expect("fork");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "request.invalid_param");
    let message = body["error"]["message"].as_str().expect("error message");
    assert!(
        message.contains("first prompt"),
        "unexpected refusal: {message}"
    );
}

#[tokio::test]
async fn create_session_lazily_starts_a_never_started_agent() {
    // Regression: after `acps init` nothing had ever spawned the agent, so
    // every session call answered `agent.not_running`.
    let harness = Harness::spawn_without_agent_start(|_| {}).await;
    assert_eq!(harness.agent_process_state().await, "stopped");

    let session_id = create_session(&harness).await;

    assert!(!session_id.is_empty());
    assert_eq!(harness.agent_process_state().await, "running");
}

#[tokio::test]
async fn restart_never_opts_a_target_out_of_lazy_start() {
    let harness = Harness::spawn_without_agent_start(|config| {
        config.agent.restart = "never".to_owned();
    })
    .await;

    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create");

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "agent.not_running");
    assert_eq!(harness.agent_process_state().await, "stopped");
}

#[tokio::test]
async fn prompt_lazily_restarts_an_agent_that_went_away() {
    let harness = Harness::spawn().await;
    let session_id = create_session(&harness).await;
    harness.stop_agent().await;
    assert_eq!(harness.agent_process_state().await, "stopped");

    // What matters here is that the request brought the agent back; the
    // re-attach that makes the prompt itself land is covered below.
    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "are you back?" }))
        .send()
        .await
        .expect("prompt");
    assert_ne!(response.status(), StatusCode::CONFLICT);
    assert_eq!(harness.agent_process_state().await, "running");
}

/// The placebo flag mirrors a restarted adapter: it answers `session/prompt`
/// with `invalidParams` for any session its own process never opened.
fn reject_unopened_session_prompt(config: &mut Config) {
    config
        .agent
        .args
        .push("--reject-unopened-session-prompt".to_owned());
}

async fn submit_prompt_response(
    harness: &Harness,
    session_id: &str,
    text: &str,
) -> reqwest::Response {
    http()
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": text }))
        .send()
        .await
        .expect("prompt")
}

async fn submit_and_settle(harness: &Harness, session_id: &str, text: &str) {
    let response = submit_prompt_response(harness, session_id, text).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("prompt json");
    let prompt_id = body["data"]["prompt_id"].as_str().expect("prompt id");
    await_prompt_settled(harness, session_id, prompt_id).await;
}

async fn event_kind_count(harness: &Harness, session_id: &str, kind: &str) -> usize {
    session_events(harness, session_id)
        .await
        .iter()
        .filter(|event| event["kind"] == kind)
        .count()
}

#[tokio::test]
async fn prompting_a_demoted_session_resumes_it_before_dispatch() {
    let harness = Harness::spawn_with(reject_unopened_session_prompt).await;
    let session_id = create_session(&harness).await;
    submit_and_settle(&harness, &session_id, "first turn").await;

    // Stops demote the row to `available`, and the next prompt lazily starts a
    // fresh adapter that has never held this session.
    harness.stop_agent().await;
    submit_and_settle(&harness, &session_id, "second turn after restart").await;

    let events = session_events(&harness, &session_id).await;
    let resumed = events
        .iter()
        .position(|event| event["kind"] == "session.resumed")
        .unwrap_or_else(|| panic!("expected a session.resumed event, saw {events:#?}"));
    let demoted = events
        .iter()
        .position(|event| event["kind"] == "session.available")
        .unwrap_or_else(|| panic!("expected a session.available event, saw {events:#?}"));
    assert!(
        demoted < resumed,
        "the re-attach must follow the demotion, events = {events:#?}"
    );

    let session: Value = http()
        .get(format!("{}/v1/sessions/{}", harness.base_url, session_id))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("get session")
        .json()
        .await
        .expect("get session json");
    assert_eq!(session["data"]["status"], "active", "{session}");
}

#[tokio::test]
async fn a_warm_session_is_prompted_without_a_second_attach() {
    let harness = Harness::spawn_with(reject_unopened_session_prompt).await;
    let session_id = create_session(&harness).await;

    for text in ["first turn", "second turn", "third turn"] {
        submit_and_settle(&harness, &session_id, text).await;
    }

    // `session/new` already attached the session on this adapter, so no turn
    // pays for a re-attach round trip.
    assert_eq!(
        event_kind_count(&harness, &session_id, "session.resumed").await,
        0
    );
    assert_eq!(
        event_kind_count(&harness, &session_id, "session.loaded").await,
        0
    );
}

#[tokio::test]
async fn a_warm_prompt_does_not_resolve_mcp_servers() {
    let home = tempfile::tempdir().expect("home tempdir");
    SecretStore::open_or_create(home.path()).expect("secret store initializes");
    let harness = Harness::spawn_with_and_home(
        |config| {
            config.mcp.servers = declared_mcp_servers();
        },
        home.path().to_path_buf(),
    )
    .await;
    let session_id = create_session(&harness).await;

    // MCP servers are an input to the re-attach path only. A secret store
    // that becomes unreadable after the session is open must not fail a
    // prompt for a session the running adapter already holds.
    std::fs::remove_file(acp_stack::secrets::secret_store_path(home.path()))
        .expect("remove secret store");
    submit_and_settle(&harness, &session_id, "warm turn").await;
}

#[tokio::test]
async fn prompting_a_demoted_session_loads_it_when_resume_is_unadvertised() {
    let harness = Harness::spawn_with(|config| {
        reject_unopened_session_prompt(config);
        config.agent.args.push("--no-cap-resume-session".to_owned());
    })
    .await;
    let session_id = create_session(&harness).await;
    harness.stop_agent().await;

    submit_and_settle(&harness, &session_id, "load me back").await;

    assert_eq!(
        event_kind_count(&harness, &session_id, "session.loaded").await,
        1
    );
    assert_eq!(
        event_kind_count(&harness, &session_id, "session.resumed").await,
        0
    );
}

#[tokio::test]
async fn a_prompt_fails_fast_when_the_agent_can_neither_resume_nor_load() {
    let harness = Harness::spawn_with(|config| {
        reject_unopened_session_prompt(config);
        config.agent.args.extend([
            "--no-cap-resume-session".to_owned(),
            "--no-cap-load-session".to_owned(),
        ]);
    })
    .await;
    let session_id = create_session(&harness).await;
    harness.stop_agent().await;

    let response = submit_prompt_response(&harness, &session_id, "nowhere to attach").await;
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    let body: Value = response.json().await.expect("prompt json");
    assert_eq!(
        body["error"]["code"], "session.reattach_unsupported",
        "{body}"
    );

    // The refusal happens before any row is written, so no prompt is left for a
    // client to poll and no turn was dispatched to the agent.
    assert_eq!(
        common::sessions::prompt_count_for_session(&harness, &session_id).await,
        0
    );
}

/// Longest the parked submission may take to reach the agent's `session/resume`.
const PARKED_RESUME_WAIT: Duration = Duration::from_secs(10);
const PARKED_RESUME_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Longest a warm submission may take while another session's submission is parked.
const WARM_SUBMIT_BUDGET: Duration = Duration::from_secs(10);
/// The session the placebo lists without this daemon having opened it.
const LISTED_AGENT_SESSION_ID: &str = "sess_listed_0";

#[tokio::test]
async fn a_parked_reattach_does_not_hold_up_another_sessions_prompt() {
    let marker_dir = tempfile::tempdir().expect("marker tempdir");
    let marker = marker_dir.path().join("resume-parked");
    let marker_arg = marker.to_string_lossy().into_owned();
    let harness = Harness::spawn_with(|config| {
        config
            .agent
            .args
            .extend(["--session-resume-stall-marker".to_owned(), marker_arg]);
    })
    .await;
    let warm_session_id = create_session(&harness).await;
    let listed: Value = http()
        .get(format!("{}/v1/sessions?sync=true", harness.base_url))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("list sessions")
        .json()
        .await
        .expect("list sessions json");
    let parked_session_id = listed["data"]["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .find(|session| session["agent_session_id"] == LISTED_AGENT_SESSION_ID)
        .and_then(|session| session["id"].as_str())
        .unwrap_or_else(|| panic!("listed session imported in {listed}"))
        .to_owned();

    // The running adapter never opened the imported session, so its submission
    // parks on a `session/resume` the agent never answers.
    let parked_submit = tokio::spawn({
        let base_url = harness.base_url.clone();
        let parked_session_id = parked_session_id.clone();
        async move {
            http()
                .post(format!("{base_url}/v1/sessions/{parked_session_id}/prompt"))
                .header("Authorization", session_bearer())
                .json(&json!({ "prompt": "parked on resume" }))
                .send()
                .await
        }
    });
    let deadline = tokio::time::Instant::now() + PARKED_RESUME_WAIT;
    while !marker.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the parked submission never reached session/resume"
        );
        tokio::time::sleep(PARKED_RESUME_POLL_INTERVAL).await;
    }

    let response = tokio::time::timeout(
        WARM_SUBMIT_BUDGET,
        submit_prompt_response(&harness, &warm_session_id, "not behind the parked one"),
    )
    .await
    .expect("a warm submission must not wait for another session's re-attach");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("prompt json");
    let prompt_id = body["data"]["prompt_id"].as_str().expect("prompt id");
    await_prompt_settled(&harness, &warm_session_id, prompt_id).await;

    assert!(
        !parked_submit.is_finished(),
        "the resume must still be parked"
    );
    parked_submit.abort();
}

#[tokio::test]
async fn load_and_resume_reject_closed_sessions() {
    let harness = Harness::spawn().await;
    let session_id = create_session(&harness).await;
    let client = http();

    let close = client
        .delete(format!("{}/v1/sessions/{}", harness.base_url, session_id))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("close");
    assert_eq!(close.status(), StatusCode::OK);

    for route in ["load", "resume"] {
        let response = client
            .post(format!(
                "{}/v1/sessions/{}/{}",
                harness.base_url, session_id, route
            ))
            .header("Authorization", session_bearer())
            .json(&json!({}))
            .send()
            .await
            .expect("session lifecycle request");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "session.closed");
    }
}

#[tokio::test]
async fn close_session_on_secondary_target_survives_array_off() {
    // Regression: close/cancel bypass the Array-enabled gate, so `acps array
    // off` never strands a live session on a non-primary target.
    let harness = Harness::spawn_with(|config| {
        config.array.enabled = true;
        let mut secondary = config.agent.clone();
        secondary.id = "codex".to_owned();
        secondary.name = "Codex".to_owned();
        config.array.targets.push(ArrayTargetConfig {
            id: "codex".to_owned(),
            agent: secondary,
        });
    })
    .await;
    let client = http();

    let start = client
        .post(format!("{}/v1/array/targets/codex/start", harness.base_url))
        .header("Authorization", admin_bearer())
        .send()
        .await
        .expect("start codex");
    assert_eq!(start.status(), StatusCode::OK);

    let create = client
        .post(format!("{}/v1/sessions?target=codex", harness.base_url))
        .header("Authorization", session_bearer())
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("create session");
    assert_eq!(create.status(), StatusCode::OK);
    let session_id = create.json::<Value>().await.expect("create json")["data"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();

    // Toggle Array off by rewriting the on-disk config; handlers re-read it.
    let mut disabled = Config::load_from_path(&harness.config_path).expect("load config");
    disabled.array.enabled = false;
    std::fs::write(
        &harness.config_path,
        disabled.to_canonical_toml().expect("canonical config"),
    )
    .expect("rewrite config");

    let close = client
        .delete(format!("{}/v1/sessions/{}", harness.base_url, session_id))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("close session");
    assert_eq!(close.status(), StatusCode::OK);
    let close_body: Value = close.json().await.expect("close json");
    assert_eq!(close_body["data"]["status"], "closed");
}

#[tokio::test]
async fn stored_session_cwd_must_remain_under_workspace_for_reuse() {
    let harness = Harness::spawn().await;
    let outside = tempfile::tempdir().expect("outside");
    let record = NewSessionRecord {
        id: "sess_bad_cwd".to_owned(),
        agent_id: "placebo".to_owned(),
        cwd: outside.path().to_string_lossy().into_owned(),
        title: None,
        metadata_json: "{}".to_owned(),
    };
    harness
        .state
        .write(move |store| store.insert_session(record))
        .await
        .expect("session inserted");

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/load",
            harness.base_url, "sess_bad_cwd"
        ))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("load");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "prompt.body_invalid");
}

#[tokio::test]
async fn stored_inner_cwd_is_valid_for_load_resume_and_fork() {
    let harness = Harness::spawn().await;
    let inner = harness.workspace_root.join("stored-inner");
    std::fs::create_dir(&inner).expect("inner dir");
    let record = NewSessionRecord {
        id: "sess_valid_cwd".to_owned(),
        agent_id: "placebo".to_owned(),
        cwd: inner.to_string_lossy().into_owned(),
        title: None,
        metadata_json: "{}".to_owned(),
    };
    harness
        .state
        .write(move |store| store.insert_session(record))
        .await
        .expect("session inserted");

    let client = http();
    for route in ["load", "resume", "fork"] {
        let response = client
            .post(format!(
                "{}/v1/sessions/{}/{}",
                harness.base_url, "sess_valid_cwd", route
            ))
            .header("Authorization", session_bearer())
            .json(&json!({}))
            .send()
            .await
            .expect("session lifecycle request");
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn explicit_load_and_resume_cwd_is_persisted_after_agent_success() {
    let harness = Harness::spawn().await;
    let session_id = create_session(&harness).await;
    let load_cwd = harness.workspace_root.join("load-cwd");
    let resume_cwd = harness.workspace_root.join("resume-cwd");
    std::fs::create_dir(&load_cwd).expect("load cwd");
    std::fs::create_dir(&resume_cwd).expect("resume cwd");
    let client = http();

    let load_body: Value = client
        .post(format!(
            "{}/v1/sessions/{}/load",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "cwd": load_cwd.to_string_lossy() }))
        .send()
        .await
        .expect("load")
        .json()
        .await
        .expect("load json");
    let canonical_load = load_cwd.canonicalize().expect("canonical load cwd");
    assert_eq!(
        load_body["data"]["cwd"],
        canonical_load.to_string_lossy().as_ref()
    );

    let resume_body: Value = client
        .post(format!(
            "{}/v1/sessions/{}/resume",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "cwd": resume_cwd.to_string_lossy() }))
        .send()
        .await
        .expect("resume")
        .json()
        .await
        .expect("resume json");
    let canonical_resume = resume_cwd.canonicalize().expect("canonical resume cwd");
    assert_eq!(
        resume_body["data"]["cwd"],
        canonical_resume.to_string_lossy().as_ref()
    );

    let stored = harness
        .state
        .read(move |store| store.get_session(&session_id))
        .await
        .expect("session lookup")
        .expect("session exists");
    assert_eq!(stored.cwd, canonical_resume.to_string_lossy());
}

#[cfg(unix)]
#[tokio::test]
async fn stored_session_cwd_symlink_escape_is_rejected_before_reuse() {
    let harness = Harness::spawn().await;
    let inner = harness.workspace_root.join("stored-cwd");
    std::fs::create_dir(&inner).expect("inner dir");
    let record = NewSessionRecord {
        id: "sess_changed_cwd".to_owned(),
        agent_id: "placebo".to_owned(),
        cwd: inner.to_string_lossy().into_owned(),
        title: None,
        metadata_json: "{}".to_owned(),
    };
    harness
        .state
        .write(move |store| store.insert_session(record))
        .await
        .expect("session inserted");
    std::fs::remove_dir(&inner).expect("remove inner");
    let outside = tempfile::tempdir().expect("outside");
    std::os::unix::fs::symlink(outside.path(), &inner).expect("replace with symlink");

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/resume",
            harness.base_url, "sess_changed_cwd"
        ))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("resume");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "prompt.body_invalid");
}

fn declared_mcp_servers() -> Vec<McpServerConfig> {
    vec![
        McpServerConfig::Stdio(McpStdioServer {
            name: "local-stdio".into(),
            command: "/bin/sh".into(),
            args: vec![],
            env: vec![],
        }),
        McpServerConfig::Http(McpHttpServer {
            name: "remote-http".into(),
            url: "https://example.invalid/mcp".into(),
            headers: vec![],
        }),
    ]
}

#[tokio::test]
async fn no_mcp_advertisement_skips_every_server_including_stdio() {
    // With no MCP capability advertised, even the stdio server is skipped.
    let home = tempfile::tempdir().expect("home tempdir");
    SecretStore::open_or_create(home.path()).expect("secret store initializes");

    let harness = Harness::spawn_with_and_home(
        |config| {
            config.mcp.servers = declared_mcp_servers();
        },
        home.path().to_path_buf(),
    )
    .await;

    let session_id = create_session(&harness).await;

    let events = harness
        .state
        .read(move |store| store.query_session_events(&session_id, None, 50))
        .await
        .expect("session events");
    assert!(
        events
            .iter()
            .all(|event| event.kind != "mcp.session_attached"),
        "{events:?}"
    );
    let skipped: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "mcp.session_skipped")
        .collect();
    assert_eq!(skipped.len(), 1, "{events:?}");
    assert!(
        skipped[0].payload_json.contains("local-stdio")
            && skipped[0].payload_json.contains("remote-http"),
        "{events:?}"
    );
}

#[tokio::test]
async fn attached_mcp_event_lists_servers_for_an_mcp_capable_agent() {
    // With `mcpCapabilities.http` advertised, both the stdio baseline and the
    // HTTP server are sent.
    let home = tempfile::tempdir().expect("home tempdir");
    SecretStore::open_or_create(home.path()).expect("secret store initializes");

    let harness = Harness::spawn_with_and_home(
        |config| {
            config.agent.args.push("--cap-mcp-http".to_owned());
            config.mcp.servers = declared_mcp_servers();
        },
        home.path().to_path_buf(),
    )
    .await;

    let created: Value = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let session_id = created["data"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();

    let events = harness
        .state
        .read(move |store| store.query_session_events(&session_id, None, 50))
        .await
        .expect("session events");
    let attached: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "mcp.session_attached")
        .collect();
    assert_eq!(attached.len(), 1, "{events:?}");
    // The create response already counts the attached row it follows.
    assert!(
        created["data"]["event_seq"].as_u64().expect("event_seq")
            >= attached[0].seq.expect("attached seq"),
        "{created}"
    );
    let payload: Value =
        serde_json::from_str(&attached[0].payload_json).expect("attached payload json");
    assert_eq!(
        payload["server_names"],
        json!(["local-stdio", "remote-http"])
    );
    assert!(
        events
            .iter()
            .all(|event| event.kind != "mcp.session_skipped"),
        "{events:?}"
    );
}

/// Room for every event of a session that has run one turn.
const SESSION_EVENT_QUERY_LIMIT: u32 = 500;

/// One server whose secret the tests seed and one whose secret starts unset.
fn mcp_servers_with_secret_refs() -> Vec<McpServerConfig> {
    vec![
        McpServerConfig::Stdio(McpStdioServer {
            name: "local-stdio".into(),
            command: "/bin/sh".into(),
            args: vec![],
            env: vec!["LOCAL_TOKEN".into()],
        }),
        McpServerConfig::Http(McpHttpServer {
            name: "remote-http".into(),
            url: "https://example.invalid/mcp".into(),
            headers: vec![HttpHeaderRef::from_ref("Authorization", "REMOTE_TOKEN")],
        }),
    ]
}

/// A store holding only the stdio server's secret.
fn secret_store_without_remote_token(home: &std::path::Path) -> SecretStore {
    let mut store = SecretStore::open_or_create(home).expect("secret store initializes");
    store
        .set_many([("LOCAL_TOKEN", "test-local-token")])
        .expect("local secret stored");
    store
}

/// Parsed payloads of one event kind in a session, oldest first.
async fn event_payloads(harness: &Harness, session_id: &str, kind: &'static str) -> Vec<Value> {
    let session_id = session_id.to_owned();
    let events = harness
        .state
        .read(move |store| store.query_session_events(&session_id, None, SESSION_EVENT_QUERY_LIMIT))
        .await
        .expect("session events");
    events
        .iter()
        .filter(|event| event.kind == kind)
        .map(|event| serde_json::from_str(&event.payload_json).expect("event payload json"))
        .collect()
}

#[tokio::test]
async fn an_mcp_server_with_an_unset_secret_is_skipped_until_the_secret_is_set() {
    let home = tempfile::tempdir().expect("home tempdir");
    let mut store = secret_store_without_remote_token(home.path());
    let harness = Harness::spawn_with_and_home(
        |config| {
            config.agent.args.push("--cap-mcp-http".to_owned());
            config.mcp.servers = mcp_servers_with_secret_refs();
        },
        home.path().to_path_buf(),
    )
    .await;

    let session_id = create_session(&harness).await;
    let attached = event_payloads(&harness, &session_id, "mcp.session_attached").await;
    assert_eq!(attached.len(), 1, "{attached:?}");
    assert_eq!(attached[0]["server_names"], json!(["local-stdio"]));
    let skipped = event_payloads(&harness, &session_id, "mcp.session_skipped").await;
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    assert_eq!(
        skipped[0]["skipped"],
        json!([{
            "name": "remote-http",
            "reason": "missing_secrets",
            "missing_secret_refs": ["REMOTE_TOKEN"],
        }])
    );

    // The running server re-reads the store once it changes on disk.
    store
        .set_many([("REMOTE_TOKEN", "test-remote-token")])
        .expect("remote secret stored");
    let session_id = create_session(&harness).await;
    let attached = event_payloads(&harness, &session_id, "mcp.session_attached").await;
    assert_eq!(
        attached[0]["server_names"],
        json!(["local-stdio", "remote-http"])
    );
    assert!(
        event_payloads(&harness, &session_id, "mcp.session_skipped")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_prompt_reattach_skips_an_mcp_server_with_an_unset_secret() {
    let home = tempfile::tempdir().expect("home tempdir");
    secret_store_without_remote_token(home.path());
    let harness = Harness::spawn_with_and_home(
        |config| {
            reject_unopened_session_prompt(config);
            config.agent.args.push("--cap-mcp-http".to_owned());
            config.mcp.servers = mcp_servers_with_secret_refs();
        },
        home.path().to_path_buf(),
    )
    .await;
    let session_id = create_session(&harness).await;
    harness.stop_agent().await;

    submit_and_settle(&harness, &session_id, "turn after restart").await;

    assert_eq!(
        event_kind_count(&harness, &session_id, "session.resumed").await,
        1
    );
    // One skip from the create, one from the re-attach.
    let skipped = event_payloads(&harness, &session_id, "mcp.session_skipped").await;
    assert_eq!(skipped.len(), 2, "{skipped:?}");
    assert_eq!(
        skipped[1]["skipped"][0]["missing_secret_refs"],
        json!(["REMOTE_TOKEN"])
    );
}

#[tokio::test]
async fn codex_openrouter_effort_pinned_on_disk_is_not_an_ignore_record() {
    // Codex with OpenRouter carries the effort in its own config file; the
    // adapter advertises no effort option there, so no ACP set is attempted.
    let home = tempfile::tempdir().expect("home tempdir");
    let mut store = SecretStore::open_or_create(home.path()).expect("secret store initializes");
    store
        .set_many([("OPENROUTER_API_KEY", "test-openrouter-key")])
        .expect("flat secret should be stored");
    let mut catalog = store.provider_credentials().clone();
    catalog.insert(
        "openrouter".to_owned(),
        acp_stack::secrets::ProviderCredentialSet::aliasless(
            acp_stack::secrets::ProviderCredential::new(
                std::collections::BTreeMap::from([(
                    "OPENROUTER_API_KEY".to_owned(),
                    "test-openrouter-key".to_owned(),
                )]),
                std::collections::BTreeMap::new(),
            ),
        ),
    );
    store
        .replace_provider_credentials(catalog, &[])
        .expect("provider credential should be stored");
    let harness = Harness::spawn_with_and_home(
        |config| {
            config.agent.id = "codex".to_owned();
            config.agent.env = vec!["OPENROUTER_API_KEY".to_owned()];
            config.agent.provider = Some(acp_stack::config::AgentProviderConfig {
                id: "openrouter".to_owned(),
                model: Some("deepseek/deepseek-v4.1-flash".to_owned()),
                api_key_ref: Some("OPENROUTER_API_KEY".to_owned()),
                custom: None,
            });
            config.agent.effort = Some("high".to_owned());
        },
        home.path().to_path_buf(),
    )
    .await;

    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert!(
        body["data"].get("ignored").is_none(),
        "a disk-pinned effort must not be reported as ignored: {body}"
    );
}

#[tokio::test]
async fn unadvertised_mode_model_and_effort_are_ignored_not_fatal() {
    // A config-declared value the agent never advertises must degrade to an
    // ignored record, not fail session create with `agent.config_provision`.
    let harness = Harness::spawn_with(|config| {
        config.agent.mode = Some("plan".to_owned());
        config.agent.model = Some("deepseek/deepseek-v4.1-flash".to_owned());
        config.agent.effort = Some("high".to_owned());
    })
    .await;

    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let ignored = body["data"]["ignored"].as_array().expect("ignored array");
    let features: Vec<&str> = ignored
        .iter()
        .filter_map(|entry| entry["feature"].as_str())
        .collect();
    assert_eq!(
        features,
        ["agent.mode", "agent.model", "agent.effort"],
        "{body}"
    );
    assert_eq!(ignored[0]["value"], "plan");
    assert_eq!(ignored[1]["value"], "deepseek/deepseek-v4.1-flash");
    assert_eq!(ignored[2]["value"], "high");

    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
    let events_session_id = session_id.clone();
    let events = harness
        .state
        .read(move |store| store.query_session_events(&events_session_id, None, 50))
        .await
        .expect("session events");
    let capability_events: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "session.capability_ignored")
        .collect();
    assert_eq!(capability_events.len(), 1, "{events:?}");
    assert!(
        capability_events[0].payload_json.contains("agent.mode")
            && capability_events[0].payload_json.contains("agent.model")
            && capability_events[0].payload_json.contains("agent.effort"),
        "{events:?}"
    );

    let prompt = http()
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "still works on agent defaults" }))
        .send()
        .await
        .expect("prompt");
    assert_eq!(prompt.status(), StatusCode::OK);
}

#[tokio::test]
async fn config_options_are_applied_snapshotted_and_settable() {
    // The placebo advertises one select (`persona`) and one boolean (`fast`);
    // the unadvertised `ghost` entry must degrade to an ignored record.
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--config-option-select".to_owned(),
            "persona=default:default,researcher".to_owned(),
            "--config-option-boolean".to_owned(),
            "fast@model_config=false".to_owned(),
        ]);
        config
            .agent
            .config_options
            .insert("fast".to_owned(), AgentConfigOptionValue::Bool(true));
        config.agent.config_options.insert(
            "persona".to_owned(),
            AgentConfigOptionValue::Text("researcher".to_owned()),
        );
        config.agent.config_options.insert(
            "ghost".to_owned(),
            AgentConfigOptionValue::Text("anything".to_owned()),
        );
    })
    .await;

    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let ignored = body["data"]["ignored"].as_array().expect("ignored array");
    assert_eq!(ignored.len(), 1, "{body}");
    assert_eq!(ignored[0]["feature"], "agent.config_option");
    assert_eq!(ignored[0]["option_id"], "ghost");
    assert_eq!(ignored[0]["value"], "anything");
    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();

    let response = http()
        .get(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .send()
        .await
        .expect("get config options");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let options = body["data"]["config_options"]
        .as_array()
        .expect("options array");
    let fast = options
        .iter()
        .find(|option| option["id"] == "fast")
        .expect("fast option");
    assert_eq!(fast["type"], "boolean");
    assert_eq!(fast["category"], "model_config");
    assert_eq!(fast["current_value"], json!(true), "{body}");
    let persona = options
        .iter()
        .find(|option| option["id"] == "persona")
        .expect("persona option");
    assert_eq!(persona["type"], "select");
    assert_eq!(persona["current_value"], "researcher", "{body}");
    assert!(persona.get("category").is_none(), "{body}");
    assert!(body["data"]["updated_at"].is_string());

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "config_id": "persona", "value": "default" }))
        .send()
        .await
        .expect("set config option");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let persona = body["data"]["config_options"]
        .as_array()
        .expect("options array")
        .iter()
        .find(|option| option["id"] == "persona")
        .cloned()
        .expect("persona option");
    assert_eq!(persona["current_value"], "default", "{body}");

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "config_id": "nope", "value": "x" }))
        .send()
        .await
        .expect("set unknown option");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "config_id": "fast", "value": "on" }))
        .send()
        .await
        .expect("set mismatched kind");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "config_id": "fast", "value": false }))
        .send()
        .await
        .expect("set boolean option");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let fast = body["data"]["config_options"]
        .as_array()
        .expect("options array")
        .iter()
        .find(|option| option["id"] == "fast")
        .cloned()
        .expect("fast option");
    assert_eq!(fast["current_value"], json!(false), "{body}");
}

#[tokio::test]
async fn config_option_notifications_refresh_the_stored_snapshot() {
    // The placebo answers `session/set_config_option` with an empty list and
    // carries the refreshed state only in a `config_option_update`
    // notification, so the GET can only see it via notification projection.
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--config-option-select".to_owned(),
            "persona=default:default,researcher".to_owned(),
            "--emit-config-option-update".to_owned(),
            "--set-config-option-responds-empty".to_owned(),
        ]);
    })
    .await;

    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();

    let response = http()
        .post(format!(
            "{}/v1/sessions/{}/config-options",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "config_id": "persona", "value": "researcher" }))
        .send()
        .await
        .expect("set config option");
    assert_eq!(response.status(), StatusCode::OK);
    // An empty agent answer must fall back to the stored snapshot.
    let body: Value = response.json().await.expect("json");
    assert!(
        !body["data"]["config_options"]
            .as_array()
            .expect("options array")
            .is_empty(),
        "{body}"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let response = http()
            .get(format!(
                "{}/v1/sessions/{}/config-options",
                harness.base_url, session_id
            ))
            .header("Authorization", session_bearer())
            .send()
            .await
            .expect("get config options");
        let body: Value = response.json().await.expect("json");
        let current = body["data"]["config_options"]
            .as_array()
            .and_then(|options| {
                options
                    .iter()
                    .find(|option| option["id"] == "persona")
                    .map(|option| option["current_value"].clone())
            });
        if current == Some(json!("researcher")) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "notification never refreshed the snapshot: {body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn advertised_current_model_yields_no_ignore_records() {
    // When the agent does advertise the configured model, nothing is ignored.
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--model-config-option".to_owned(),
            "deepseek/deepseek-v4.1-flash".to_owned(),
            "--model-config-option-id".to_owned(),
            "agent-model".to_owned(),
        ]);
        config.agent.model = Some("deepseek/deepseek-v4.1-flash".to_owned());
    })
    .await;

    let response = http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert!(
        body["data"].get("ignored").is_none(),
        "ignored must be omitted when empty: {body}"
    );

    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
    let events = harness
        .state
        .read(move |store| store.query_session_events(&session_id, None, 50))
        .await
        .expect("session events");
    assert!(
        events
            .iter()
            .all(|event| event.kind != "session.capability_ignored"),
        "{events:?}"
    );
}

#[tokio::test]
async fn bare_configured_model_applies_as_its_qualified_advertised_value() {
    // The adapter advertises only provider-qualified values; the config holds the bare id.
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--model-config-option".to_owned(),
            "opencode-go/deepseek-v4.1-flash".to_owned(),
        ]);
        config.agent.model = Some("deepseek-v4.1-flash".to_owned());
    })
    .await;

    let response = create_session_response(&harness).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert!(body["data"].get("ignored").is_none(), "{body}");
}

#[tokio::test]
async fn create_session_skips_setting_values_session_new_already_reports() {
    // The placebo refuses every `session/set_config_option` and `session/set_mode`, so
    // the create succeeds only if acps sends no set for a model, effort, generic option,
    // or native mode the session already sits on.
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--fail-set-config-option".to_owned(),
            "--fail-set-mode".to_owned(),
            "--model-config-option".to_owned(),
            "deepseek/deepseek-v4.1-flash".to_owned(),
            "--config-option-select".to_owned(),
            "reasoning_effort@thought_level=high:low,high".to_owned(),
            "--config-option-boolean".to_owned(),
            "fast@model_config=true".to_owned(),
            "--session-mode".to_owned(),
            "default".to_owned(),
            "--session-mode".to_owned(),
            "plan".to_owned(),
            "--session-mode-current".to_owned(),
            "plan".to_owned(),
        ]);
        config.agent.model = Some("deepseek/deepseek-v4.1-flash".to_owned());
        config.agent.effort = Some("high".to_owned());
        config.agent.mode = Some("plan".to_owned());
        config.agent.config_options.insert(
            "fast".to_owned(),
            acp_stack::config::AgentConfigOptionValue::Bool(true),
        );
    })
    .await;

    let response = create_session_response(&harness).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert!(
        body["data"].get("ignored").is_none(),
        "every configured value is current, so nothing is ignored: {body}"
    );
    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
    let prompt = http()
        .post(format!(
            "{}/v1/sessions/{}/prompt",
            harness.base_url, session_id
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "the boot model is the configured one" }))
        .send()
        .await
        .expect("prompt");
    assert_eq!(prompt.status(), StatusCode::OK);
}

async fn create_session_response(harness: &Harness) -> reqwest::Response {
    http()
        .post(format!("{}/v1/sessions", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("create")
}

#[tokio::test]
async fn create_session_rejection_carries_the_adapter_error_in_details() {
    let harness = Harness::spawn_with(|config| {
        config.agent.args.push("--session-new-error".to_owned());
    })
    .await;

    let response = create_session_response(&harness).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(response.headers().contains_key("x-request-id"));
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "agent.request_failed");
    assert_eq!(
        body["error"]["details"],
        json!({ "acp_error": { "code": -32000, "message": "fake session/new failure" } })
    );
}

#[tokio::test]
async fn create_session_after_the_agent_exits_mid_request_has_empty_details() {
    let harness = Harness::spawn_with(|config| {
        config.agent.args.push("--session-new-exit".to_owned());
    })
    .await;

    let response = create_session_response(&harness).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "agent.request_failed");
    assert_eq!(
        body["error"]["message"],
        "agent request `session/new` failed"
    );
    assert_eq!(body["error"]["details"], json!({}));
}

#[tokio::test]
async fn create_session_rejection_details_are_redacted() {
    acp_stack::redaction::register_secret_values(["LeakCanary-7Qz93x"]);
    let harness = Harness::spawn_with(|config| {
        config.agent.args.extend([
            "--session-new-error-detail".to_owned(),
            "key LeakCanary-7Qz93x and sk-AbCdEf123456".to_owned(),
        ]);
    })
    .await;

    let response = create_session_response(&harness).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body: Value = response.json().await.expect("json");
    let acp_error = &body["error"]["details"]["acp_error"];
    assert_eq!(acp_error["code"], -32000);
    assert_eq!(
        acp_error["message"],
        "fake session/new failure: key [redacted] and [redacted]"
    );
    assert_eq!(
        acp_error["data"],
        json!({ "detail": "key [redacted] and [redacted]" })
    );
}
