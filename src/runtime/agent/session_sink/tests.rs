fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).expect("test payload is JSON")
}

#[test]
fn extract_usage_payload_picks_up_top_level_usage_object() {
    let payload = json(
        r#"{"usage": {"input_tokens": 12, "output_tokens": 34, "context_window_max": 200000}}"#,
    );
    let usage =
        super::extract_usage_payload("sess_x", &payload).expect("usage should be extracted");
    assert_eq!(usage["input_tokens"].as_i64(), Some(12));
    assert_eq!(usage["output_tokens"].as_i64(), Some(34));
    assert_eq!(usage["context_window_max"].as_i64(), Some(200000));
    assert_eq!(usage["session_id"].as_str(), Some("sess_x"));
}

#[test]
fn extract_usage_payload_walks_nested_paths() {
    let payload = json(r#"{"update": {"usage": {"input_tokens": 5}}}"#);
    let usage =
        super::extract_usage_payload("sess_y", &payload).expect("usage should be extracted");
    assert_eq!(usage["input_tokens"].as_i64(), Some(5));
    // Output tokens absent: must NOT be serialized rather than written as 0.
    assert!(usage.get("output_tokens").is_none());
}

#[test]
fn extract_usage_payload_normalizes_standard_usage_update() {
    let payload = json(
        r#"{"sessionId":"agent_sess","update":{"sessionUpdate":"usage_update","used":4096,"size":32768,"cost":{"amount":1.25,"currency":"USD"}}}"#,
    );
    let usage =
        super::extract_usage_payload("sess_local", &payload).expect("standard usage extracted");
    assert_eq!(usage["session_id"], "sess_local");
    assert_eq!(usage["context_window_used"], 4096);
    assert_eq!(usage["context_window_max"], 32768);
    assert_eq!(usage["cost_amount"], 1.25);
    assert_eq!(usage["cost_currency"], "USD");
    assert!(usage.get("input_tokens").is_none());
}

#[test]
fn extract_usage_payload_returns_none_when_shape_unknown() {
    assert!(super::extract_usage_payload("sess_z", &json("{}")).is_none());
    assert!(super::extract_usage_payload("sess_z", &json(r#"{"update":{"foo":"bar"}}"#)).is_none());
}

#[test]
fn extract_usage_payload_rejects_negative_numbers() {
    let payload = json(r#"{"usage": {"input_tokens": -5, "output_tokens": 3}}"#);
    let usage = super::extract_usage_payload("s", &payload).expect("partial usage");
    assert!(usage.get("input_tokens").is_none());
    assert_eq!(usage["output_tokens"].as_i64(), Some(3));
}

#[test]
fn extract_execute_tool_call_lifts_command_from_raw_input() {
    // Serialized shape of an ACP `tool_call` update from a built-in shell tool.
    let payload = json(
        r#"{"sessionId":"sess_1","update":{"sessionUpdate":"tool_call","toolCallId":"call_1","title":"uname -a","kind":"execute","status":"in_progress","rawInput":{"command":"uname -a","description":"print kernel info"}}}"#,
    );
    let event = super::extract_execute_tool_call("sess_local", &payload)
        .expect("execute tool call extracted");
    assert_eq!(event["session_id"].as_str(), Some("sess_local"));
    assert_eq!(event["tool_call_id"].as_str(), Some("call_1"));
    assert_eq!(event["status"].as_str(), Some("in_progress"));
    assert_eq!(event["title"].as_str(), Some("uname -a"));
    assert_eq!(event["command"].as_str(), Some("uname -a"));
}

#[test]
fn extract_execute_tool_call_accepts_updates_that_restate_kind() {
    let payload = json(
        r#"{"sessionId":"sess_1","update":{"sessionUpdate":"tool_call_update","toolCallId":"call_1","kind":"execute","status":"completed"}}"#,
    );
    let event = super::extract_execute_tool_call("sess_local", &payload)
        .expect("execute tool call update extracted");
    assert_eq!(event["status"].as_str(), Some("completed"));
    assert!(event.get("command").is_none());
}

#[test]
fn extract_execute_tool_call_ignores_other_updates() {
    let read_call = json(
        r#"{"update":{"sessionUpdate":"tool_call","toolCallId":"call_2","kind":"read","status":"pending"}}"#,
    );
    assert!(super::extract_execute_tool_call("s", &read_call).is_none());
    // ACP requires `kind` only on the initial tool_call, so an update without a
    // restated kind must not fire.
    let bare_update = json(
        r#"{"update":{"sessionUpdate":"tool_call_update","toolCallId":"call_1","status":"completed"}}"#,
    );
    assert!(super::extract_execute_tool_call("s", &bare_update).is_none());
    let chunk = json(
        r#"{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}"#,
    );
    assert!(super::extract_execute_tool_call("s", &chunk).is_none());
}

use crate::state::{NewPromptRecord, NewSessionRecord, PromptStatus, StateHandle, StateStore};
use rusqlite::params;

const STREAMED_CHUNK: &str = r#"{"sessionId":"agent_sess","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}"#;

#[test]
fn a_streamed_update_appends_its_row_and_touches_the_running_prompt() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let path = tempdir.path().join("state.sqlite");
    let store = StateStore::open(&path).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session(NewSessionRecord {
            id: "sess_touch".to_owned(),
            agent_id: "fake".to_owned(),
            cwd: "/tmp".to_owned(),
            title: None,
            metadata_json: "{}".to_owned(),
        })
        .expect("session inserted");
    store
        .insert_prompt(NewPromptRecord {
            id: "prm_touch".to_owned(),
            session_id: "sess_touch".to_owned(),
            prompt_json: "[]".to_owned(),
        })
        .expect("prompt inserted");
    store
        .update_prompt_status(
            "prm_touch",
            PromptStatus::Running,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("prompt flipped to running");

    // Aged into the past because the real insert-to-touch delta is too small for
    // the string comparison to be reliable.
    let aged = "2020-01-01T00:00:00.000000000Z";
    let connection =
        rusqlite::Connection::open(store.path()).expect("open sqlite for age override");
    connection
        .execute(
            "UPDATE prompts SET updated_at = ?1 WHERE id = ?2",
            params![aged, "prm_touch"],
        )
        .expect("force-set updated_at");
    drop(connection);
    let head_before = store
        .get_session("sess_touch")
        .expect("session lookup")
        .expect("session exists")
        .event_seq;

    let event = store
        .append_session_update("sess_touch", "session.update", STREAMED_CHUNK)
        .expect("update appended");

    assert_eq!(event.seq, Some(head_before + 1));
    assert_eq!(event.source, crate::state::EVENT_SOURCE_ACP);
    let prompt = store
        .get_prompt("prm_touch")
        .expect("prompt lookup")
        .expect("prompt exists");
    assert_eq!(
        prompt.updated_at, event.created_at,
        "the touch lands with the row"
    );
    assert_eq!(
        prompt.status, "running",
        "touch must preserve the running status"
    );
}

#[test]
fn a_streamed_update_without_an_in_flight_prompt_still_appends() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let path = tempdir.path().join("state.sqlite");
    let store = StateStore::open(&path).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session(NewSessionRecord {
            id: "sess_empty".to_owned(),
            agent_id: "fake".to_owned(),
            cwd: "/tmp".to_owned(),
            title: None,
            metadata_json: "{}".to_owned(),
        })
        .expect("session inserted");

    let event = store
        .append_session_update("sess_empty", "session.update", STREAMED_CHUNK)
        .expect("update appended");

    assert_eq!(event.seq, Some(1));
    assert!(matches!(
        store.append_session_update("sess_empty", "session.update", "not-json"),
        Err(crate::error::StackError::InvalidEventPayload)
    ));
}

#[tokio::test]
async fn writer_persists_derived_tool_execute_event() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            },
        )
        .expect("session inserted");
    let state = StateHandle::start(store).expect("start state handle");

    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let payload = r#"{"sessionId":"agent_sess_1","update":{"sessionUpdate":"tool_call","toolCallId":"call_1","title":"uname -a","kind":"execute","status":"in_progress","rawInput":{"command":"uname -a"}}}"#;
    sink.append("agent_sess_1", "session.update", payload).await;
    sink.flush().await;

    let derived = state
        .read(|store| {
            store.query_events(crate::state::LogFilter {
                limit: 10,
                kind: Some("tool.execute"),
                source: Some("acp"),
                ..Default::default()
            })
        })
        .await
        .expect("query derived events");
    assert_eq!(derived.len(), 1, "expected one derived tool.execute event");
    assert!(derived[0].payload_json.contains("\"command\":\"uname -a\""));
    assert!(
        derived[0]
            .payload_json
            .contains("\"session_id\":\"sess_local\"")
    );
    let verbatim = state
        .read(|store| {
            store.query_events(crate::state::LogFilter {
                limit: 10,
                kind: Some("session.update"),
                source: Some("acp"),
                ..Default::default()
            })
        })
        .await
        .expect("query verbatim events");
    assert_eq!(verbatim.len(), 1, "expected the verbatim session.update");
}

#[tokio::test]
async fn writer_persists_normalized_standard_usage_event() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            },
        )
        .expect("session inserted");
    let state = StateHandle::start(store).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let payload = r#"{"sessionId":"agent_sess_1","update":{"sessionUpdate":"usage_update","used":2048,"size":8192,"cost":{"amount":0.75,"currency":"EUR"}}}"#;
    sink.append("agent_sess_1", "session.update", payload).await;
    sink.flush().await;

    let events = state
        .read(|store| {
            store.query_events(crate::state::LogFilter {
                limit: 10,
                kind: Some("usage.reported"),
                source: Some("acp"),
                ..Default::default()
            })
        })
        .await
        .expect("query usage events");
    assert_eq!(events.len(), 1);
    let usage: serde_json::Value =
        serde_json::from_str(&events[0].payload_json).expect("usage JSON");
    assert_eq!(usage["context_window_used"], 2048);
    assert_eq!(usage["context_window_max"], 8192);
    assert_eq!(usage["cost_amount"], 0.75);
    assert_eq!(usage["cost_currency"], "EUR");
}

#[test]
fn session_info_updates_patch_title_and_agent_metadata() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: Some("original".to_owned()),
                metadata_json: r#"{"preserved":true,"agent_meta":{"old":true}}"#.to_owned(),
            },
        )
        .expect("session inserted");
    let metadata_update = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "session_info_update",
            "updatedAt": "2026-07-20T01:02:03Z",
            "_meta": {"origin": "agent"}
        }
    });
    super::project_session_info_update(&store, "sess_local", &metadata_update)
        .expect("metadata projection");
    {
        let session = store
            .get_session("sess_local")
            .expect("session lookup")
            .expect("session exists");
        assert_eq!(session.title.as_deref(), Some("original"));
        assert_ne!(session.updated_at, "2026-07-20T01:02:03Z");
        let metadata: serde_json::Value =
            serde_json::from_str(&session.metadata_json).expect("metadata JSON");
        assert_eq!(metadata["preserved"], true);
        assert_eq!(metadata["agent_updated_at"], "2026-07-20T01:02:03Z");
        assert_eq!(metadata["agent_meta"]["origin"], "agent");
    }

    let clear_update = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "session_info_update",
            "title": null,
            "updatedAt": null
        }
    });
    super::project_session_info_update(&store, "sess_local", &clear_update)
        .expect("clear projection");
    {
        let session = store
            .get_session("sess_local")
            .expect("session lookup")
            .expect("session exists");
        assert_eq!(session.title, None);
        let metadata: serde_json::Value =
            serde_json::from_str(&session.metadata_json).expect("metadata JSON");
        assert!(metadata["agent_updated_at"].is_null());
        assert_eq!(metadata["agent_meta"]["origin"], "agent");
        assert_eq!(metadata["preserved"], true);
    }

    let title_update = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "session_info_update",
            "title": "renamed"
        }
    });
    super::project_session_info_update(&store, "sess_local", &title_update)
        .expect("title projection");
    let session = store
        .get_session("sess_local")
        .expect("session lookup")
        .expect("session exists");
    assert_eq!(session.title.as_deref(), Some("renamed"));
    let metadata: serde_json::Value =
        serde_json::from_str(&session.metadata_json).expect("metadata JSON");
    assert!(metadata["agent_updated_at"].is_null());
    assert_eq!(metadata["agent_meta"]["origin"], "agent");
    assert_eq!(metadata["preserved"], true);
}

#[test]
fn available_commands_updates_replace_stored_list() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: r#"{"preserved":true,"agent_meta":{"old":true}}"#.to_owned(),
            },
        )
        .expect("session inserted");

    let advertise = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {
                    "name": "compact",
                    "description": "Summarize the conversation",
                    "input": {"hint": "optional instructions"},
                    "_meta": {"opaque": true}
                },
                {"name": "init", "description": "Create AGENTS.md"}
            ]
        }
    });
    super::project_available_commands_update(&store, "sess_local", &advertise)
        .expect("commands projection");
    {
        let session = store
            .get_session("sess_local")
            .expect("session lookup")
            .expect("session exists");
        let metadata: serde_json::Value =
            serde_json::from_str(&session.metadata_json).expect("metadata JSON");
        let commands = metadata["available_commands"]
            .as_array()
            .expect("commands array");
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["name"], "compact");
        assert_eq!(commands[0]["description"], "Summarize the conversation");
        assert_eq!(commands[0]["input_hint"], "optional instructions");
        assert!(commands[0].get("_meta").is_none());
        assert_eq!(commands[1]["name"], "init");
        assert!(commands[1].get("input_hint").is_none());
        assert!(metadata["available_commands_updated_at"].is_string());
        assert_eq!(metadata["preserved"], true);
        assert_eq!(metadata["agent_meta"]["old"], true);
    }

    let replace = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {"name": "review", "description": "Review changes"}
            ]
        }
    });
    super::project_available_commands_update(&store, "sess_local", &replace)
        .expect("replace projection");
    {
        let session = store
            .get_session("sess_local")
            .expect("session lookup")
            .expect("session exists");
        let metadata: serde_json::Value =
            serde_json::from_str(&session.metadata_json).expect("metadata JSON");
        let commands = metadata["available_commands"]
            .as_array()
            .expect("commands array");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0]["name"], "review");
    }

    // An empty list is a legitimate advertisement, not a no-op.
    let clear = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": []
        }
    });
    super::project_available_commands_update(&store, "sess_local", &clear)
        .expect("clear projection");
    let session = store
        .get_session("sess_local")
        .expect("session lookup")
        .expect("session exists");
    let metadata: serde_json::Value =
        serde_json::from_str(&session.metadata_json).expect("metadata JSON");
    assert_eq!(
        metadata["available_commands"]
            .as_array()
            .expect("commands array")
            .len(),
        0
    );
}

#[test]
fn config_option_updates_replace_stored_snapshot() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: r#"{"preserved":true}"#.to_owned(),
            },
        )
        .expect("session inserted");

    let advertise = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [
                {
                    "id": "reasoning_effort",
                    "name": "Reasoning Effort",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "high",
                    "options": [
                        {"value": "low", "name": "Low"},
                        {"value": "high", "name": "High"}
                    ]
                },
                {
                    "id": "fast",
                    "name": "Fast mode",
                    "category": "model_config",
                    "type": "boolean",
                    "currentValue": true
                },
                {
                    "id": "_custom",
                    "name": "Custom",
                    "type": "select",
                    "currentValue": "a",
                    "options": [{"value": "a", "name": "A"}]
                }
            ]
        }
    });
    super::project_config_options_update(&store, "sess_local", &advertise)
        .expect("config-option projection");
    {
        let session = store
            .get_session("sess_local")
            .expect("session lookup")
            .expect("session exists");
        let metadata: serde_json::Value =
            serde_json::from_str(&session.metadata_json).expect("metadata JSON");
        let options = metadata["config_options"]
            .as_array()
            .expect("options array");
        assert_eq!(options.len(), 3);
        assert_eq!(options[0]["id"], "reasoning_effort");
        assert_eq!(options[0]["category"], "thought_level");
        assert_eq!(options[0]["current_value"], "high");
        assert_eq!(options[1]["id"], "fast");
        assert_eq!(options[1]["category"], "model_config");
        // A boolean current value stays a JSON bool, never the string "true".
        assert_eq!(options[1]["current_value"], serde_json::json!(true));
        assert!(options[1].get("options").is_none());
        assert_eq!(options[2]["id"], "_custom");
        assert!(options[2].get("category").is_none());
        assert!(metadata["config_options_updated_at"].is_string());
        assert_eq!(metadata["preserved"], true);
    }

    let replace = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [
                {
                    "id": "fast",
                    "name": "Fast mode",
                    "category": "model_config",
                    "type": "boolean",
                    "currentValue": false
                }
            ]
        }
    });
    super::project_config_options_update(&store, "sess_local", &replace)
        .expect("replace projection");
    let session = store
        .get_session("sess_local")
        .expect("session lookup")
        .expect("session exists");
    let metadata: serde_json::Value =
        serde_json::from_str(&session.metadata_json).expect("metadata JSON");
    let options = metadata["config_options"]
        .as_array()
        .expect("options array");
    assert_eq!(options.len(), 1);
    assert_eq!(options[0]["current_value"], serde_json::json!(false));
}

#[test]
fn available_commands_projection_ignores_other_updates_and_truncates_over_cap() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            },
        )
        .expect("session inserted");

    let chunk = json(
        r#"{"sessionId":"agent_sess_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}}"#,
    );
    super::project_available_commands_update(&store, "sess_local", &chunk).expect("chunk no-op");
    let bare = json(r#"{"sessionId":"agent_sess_1"}"#);
    super::project_available_commands_update(&store, "sess_local", &bare).expect("bare no-op");
    {
        let session = store
            .get_session("sess_local")
            .expect("session lookup")
            .expect("session exists");
        let metadata: serde_json::Value =
            serde_json::from_str(&session.metadata_json).expect("metadata JSON");
        assert!(metadata.get("available_commands").is_none());
    }

    let commands: Vec<serde_json::Value> = (0..crate::state::MAX_SESSION_AVAILABLE_COMMANDS + 5)
        .map(|index| serde_json::json!({"name": format!("cmd{index}"), "description": ""}))
        .collect();
    let oversized = serde_json::json!({
        "sessionId": "agent_sess_1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": commands
        }
    });
    super::project_available_commands_update(&store, "sess_local", &oversized)
        .expect("oversized projection");
    let session = store
        .get_session("sess_local")
        .expect("session lookup")
        .expect("session exists");
    let metadata: serde_json::Value =
        serde_json::from_str(&session.metadata_json).expect("metadata JSON");
    assert_eq!(
        metadata["available_commands"]
            .as_array()
            .expect("commands array")
            .len(),
        crate::state::MAX_SESSION_AVAILABLE_COMMANDS
    );
}

#[tokio::test]
async fn writer_projects_available_commands_and_keeps_raw_event() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            },
        )
        .expect("session inserted");
    let state = StateHandle::start(store).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let payload = r#"{"sessionId":"agent_sess_1","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"compact","description":"Summarize","input":{"hint":"optional"}}]}}"#;

    sink.append("agent_sess_1", "session.update", payload).await;
    sink.flush().await;

    let events = state
        .read(|store| {
            store.query_events(crate::state::LogFilter {
                limit: 10,
                kind: Some("session.update"),
                source: Some("acp"),
                ..Default::default()
            })
        })
        .await
        .expect("query raw events");
    assert_eq!(events.len(), 1);
    let session = state
        .read(|store| store.get_session("sess_local"))
        .await
        .expect("session lookup")
        .expect("session exists");
    let metadata: serde_json::Value =
        serde_json::from_str(&session.metadata_json).expect("metadata JSON");
    let commands = metadata["available_commands"]
        .as_array()
        .expect("commands array");
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["name"], "compact");
    assert_eq!(commands[0]["input_hint"], "optional");
}

#[tokio::test]
async fn writer_keeps_raw_session_info_when_projection_fails() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: Some("original".to_owned()),
                metadata_json: "[]".to_owned(),
            },
        )
        .expect("session inserted");
    let state = StateHandle::start(store).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let payload = r#"{"sessionId":"agent_sess_1","update":{"sessionUpdate":"session_info_update","title":"renamed"}}"#;

    sink.append("agent_sess_1", "session.update", payload).await;
    sink.flush().await;

    let events = state
        .read(|store| {
            store.query_events(crate::state::LogFilter {
                limit: 10,
                kind: Some("session.update"),
                source: Some("acp"),
                ..Default::default()
            })
        })
        .await
        .expect("query raw events");
    assert_eq!(events.len(), 1);
    let session = state
        .read(|store| store.get_session("sess_local"))
        .await
        .expect("session lookup")
        .expect("session exists");
    assert_eq!(session.title.as_deref(), Some("original"));
}

#[tokio::test]
async fn drain_makes_every_earlier_append_durable_and_keeps_the_sink_open() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            },
        )
        .expect("session inserted");
    let state = StateHandle::start(store).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let payload = r#"{"sessionId":"agent_sess_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"tail"}}}"#;

    sink.append("agent_sess_1", "session.update", payload).await;
    sink.append("agent_sess_1", "session.update", payload).await;
    sink.drain().await;

    let count_rows = || {
        let state = state.clone();
        async move {
            state
                .read(|store| {
                    store.query_events(crate::state::LogFilter {
                        limit: 10,
                        kind: Some("session.update"),
                        source: Some("acp"),
                        ..Default::default()
                    })
                })
                .await
                .expect("query raw events")
                .len()
        }
    };
    assert_eq!(count_rows().await, 2, "rows durable at drain");

    sink.append("agent_sess_1", "session.update", payload).await;
    sink.drain().await;
    assert_eq!(count_rows().await, 3, "sink accepts appends after drain");

    sink.flush().await;
    sink.drain().await;
    assert_eq!(count_rows().await, 3, "drain on a flushed sink returns");
}

fn sink_store_with_session(tempdir: &tempfile::TempDir) -> StateStore {
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            },
        )
        .expect("session inserted");
    store
}

fn chunk_payload(text: &str) -> String {
    format!(
        r#"{{"sessionId":"agent_sess_1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{text}"}}}}}}"#
    )
}

async fn raw_update_payloads(state: &StateHandle) -> Vec<String> {
    state
        .read(|store| {
            store.query_events(crate::state::LogFilter {
                limit: 10,
                kind: Some("session.update"),
                source: Some("acp"),
                ..Default::default()
            })
        })
        .await
        .expect("query raw events")
        .into_iter()
        .map(|event| event.payload_json)
        .collect()
}

#[tokio::test]
async fn a_failing_row_in_a_batch_rolls_back_alone() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = sink_store_with_session(&tempdir);
    rusqlite::Connection::open(store.path())
        .expect("second connection")
        .execute_batch(
            "CREATE TRIGGER block_poison BEFORE INSERT ON events \
             WHEN NEW.payload_json LIKE '%poison%' \
             BEGIN SELECT RAISE(ABORT, 'forced row failure'); END;",
        )
        .expect("trigger installed");
    let state = StateHandle::start(store).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());

    // With the session id cached, an append never yields on this single-threaded
    // runtime, so all three rows are queued before the sink's writer task runs and
    // it takes them in one batch.
    assert_eq!(
        sink.local_session_id("agent_sess_1").await.as_deref(),
        Some("sess_local")
    );
    for text in ["first", "poison", "last"] {
        sink.append("agent_sess_1", "session.update", &chunk_payload(text))
            .await;
    }
    sink.drain().await;

    let payloads = raw_update_payloads(&state).await;
    assert_eq!(payloads.len(), 2, "{payloads:?}");
    assert!(payloads.iter().any(|payload| payload.contains("first")));
    assert!(payloads.iter().any(|payload| payload.contains("last")));
}

#[tokio::test]
async fn a_forgotten_session_drops_later_updates() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let state = StateHandle::start(sink_store_with_session(&tempdir)).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    sink.append("agent_sess_1", "session.update", &chunk_payload("cached"))
        .await;
    sink.drain().await;
    assert_eq!(raw_update_payloads(&state).await.len(), 1);

    state
        .write(|store| store.delete_session("sess_local"))
        .await
        .expect("delete session");
    sink.forget_session("agent_sess_1").await;
    sink.append("agent_sess_1", "session.update", &chunk_payload("late"))
        .await;
    sink.drain().await;

    assert!(raw_update_payloads(&state).await.is_empty());
}

#[tokio::test]
async fn session_cwd_resolves_local_session_record() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    store
        .insert_session_for_target(
            "target_a",
            "agent_sess_1".to_owned(),
            NewSessionRecord {
                id: "sess_local".to_owned(),
                agent_id: "target_a".to_owned(),
                cwd: "/tmp/session-sub".to_owned(),
                title: None,
                metadata_json: "{}".to_owned(),
            },
        )
        .expect("session inserted");
    let state = StateHandle::start(store).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state);

    assert_eq!(
        sink.session_cwd("agent_sess_1").await,
        Some("/tmp/session-sub".to_owned())
    );
    assert_eq!(sink.session_cwd("agent_sess_unknown").await, None);
}

#[tokio::test]
async fn change_capture_maps_same_agent_session_id_to_each_array_target() {
    use crate::runtime::agent::session_changes::SessionChangesHandle;
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};
    use agent_client_protocol::v1::schema::{
        Diff, SessionUpdate, ToolCall, ToolCallContent, ToolKind,
    };

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    for (target_id, local_id) in [("target_a", "sess_local_a"), ("target_b", "sess_local_b")] {
        store
            .insert_session_for_target(
                target_id,
                "shared_agent_session".to_owned(),
                NewSessionRecord {
                    id: local_id.to_owned(),
                    agent_id: target_id.to_owned(),
                    cwd: "/tmp".to_owned(),
                    title: None,
                    metadata_json: "{}".to_owned(),
                },
            )
            .expect("session inserted");
    }
    let state = StateHandle::start(store).expect("start state handle");
    let changes = SessionChangesHandle::new();
    let sink_a = StateStoreSessionSink::with_session_changes(
        "target_a".to_owned(),
        state.clone(),
        changes.clone(),
    );
    let sink_b =
        StateStoreSessionSink::with_session_changes("target_b".to_owned(), state, changes.clone());
    let update_for = |new_text: &str| {
        SessionUpdate::ToolCall(
            ToolCall::new("call", "edit file")
                .kind(ToolKind::Edit)
                .content(vec![ToolCallContent::Diff(
                    Diff::new("/workspace/file", new_text).old_text("before"),
                )]),
        )
    };

    assert!(
        sink_a
            .capture_session_update("shared_agent_session", &update_for("target a"))
            .await
    );
    assert!(
        sink_b
            .capture_session_update("shared_agent_session", &update_for("target b"))
            .await
    );

    let snapshot_a =
        serde_json::to_value(changes.snapshot("sess_local_a").await).expect("snapshot a JSON");
    let snapshot_b =
        serde_json::to_value(changes.snapshot("sess_local_b").await).expect("snapshot b JSON");
    assert_eq!(
        snapshot_a["tool_calls"][0]["content"][0]["newText"],
        "target a"
    );
    assert_eq!(
        snapshot_b["tool_calls"][0]["content"][0]["newText"],
        "target b"
    );
}

#[tokio::test]
async fn change_capture_accepts_non_tool_updates_without_a_session_lookup() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};
    use agent_client_protocol::v1::schema::{
        ContentBlock, ContentChunk, SessionUpdate, TextContent,
    };

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    let sink = StateStoreSessionSink::new(
        "target".to_owned(),
        StateHandle::start(store).expect("start state handle"),
    );

    let chunk = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
        TextContent::new("hello"),
    )));
    assert!(
        sink.capture_session_update("agent_sess_unknown", &chunk)
            .await
    );
}

#[tokio::test]
async fn the_last_stamped_chunk_id_is_taken_once_per_session() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};
    use agent_client_protocol::v1::schema::{
        ContentBlock, ContentChunk, MessageId, SessionUpdate, TextContent,
    };

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    let sink = StateStoreSessionSink::new(
        "target".to_owned(),
        StateHandle::start(store).expect("start state handle"),
    );
    let stamped = |id: &str| {
        SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new("hi")))
                .message_id(MessageId::new(id)),
        )
    };
    let unstamped = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
        TextContent::new("hi"),
    )));

    let last_id = async |agent_session_id: &str| {
        sink.take_turn_anchors(agent_session_id)
            .await
            .agent_message_id
    };
    assert!(last_id("agent_sess_1").await.is_none());

    sink.capture_session_update("agent_sess_1", &stamped("msg_a"))
        .await;
    sink.capture_session_update("agent_sess_1", &stamped("msg_b"))
        .await;
    // A chunk without an id neither replaces nor clears the newest stamped one.
    sink.capture_session_update("agent_sess_1", &unstamped)
        .await;
    sink.capture_session_update("agent_sess_2", &stamped("msg_other"))
        .await;

    assert_eq!(last_id("agent_sess_1").await.as_deref(), Some("msg_b"));
    assert!(
        last_id("agent_sess_1").await.is_none(),
        "taking clears the slot"
    );
    assert_eq!(
        last_id("agent_sess_2").await.as_deref(),
        Some("msg_other"),
        "slots are per agent session"
    );

    sink.capture_session_update("agent_sess_1", &stamped("msg_deleted"))
        .await;
    sink.forget_session("agent_sess_1").await;
    assert!(
        last_id("agent_sess_1").await.is_none(),
        "forgetting a deleted session clears its slot"
    );
}

/// The cursor before a live prompt lies after the last entity the client held when the
/// prompt was sent; a cursor anchored anywhere else names another position.
#[tokio::test]
async fn the_first_cursor_anchored_before_the_prompt_is_kept() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};
    use agent_client_protocol::v1::schema::{
        ContentBlock, ContentChunk, CursorAnchor, CursorAnchorPosition, CursorCapabilities,
        CursorForkCapabilities, CursorMessageAnchor, CursorUpdate, MessageId, SessionUpdate,
        TextContent,
    };

    let tempdir = tempfile::tempdir().expect("tempdir");
    let store = StateStore::open(tempdir.path().join("state.sqlite")).expect("state open");
    store.migrate().expect("migrate");
    let sink = StateStoreSessionSink::new(
        "target".to_owned(),
        StateHandle::start(store).expect("start state handle"),
    );
    let anchor = |message_id: &'static str, position| {
        CursorAnchor::AgentMessage(CursorMessageAnchor::new(message_id, position))
    };
    let fork_capable = || CursorCapabilities::new().fork(CursorForkCapabilities::new());
    let announce = |id: &str, anchor: CursorAnchor| {
        SessionUpdate::CursorUpdate(
            CursorUpdate::new(id)
                .anchor(anchor)
                .capabilities(fork_capable()),
        )
    };
    let after_prev = || anchor("msg_prev", CursorAnchorPosition::After);

    // The previous turn's last message, then the dispatch of the next prompt.
    sink.capture_session_update(
        "agent_sess_1",
        &SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new("done")))
                .message_id(MessageId::new("msg_prev")),
        ),
    )
    .await;
    sink.take_turn_anchors("agent_sess_1").await;

    // A patch to a known cursor carries no anchor, a cursor fork does not accept is no fork
    // point, and cursors placed anywhere but after `msg_prev` name other positions.
    for update in [
        SessionUpdate::CursorUpdate(CursorUpdate::new("cur_patch").capabilities(fork_capable())),
        SessionUpdate::CursorUpdate(
            CursorUpdate::new("cur_rewind_only")
                .anchor(after_prev())
                .capabilities(CursorCapabilities::new()),
        ),
        announce(
            "cur_earlier",
            anchor("msg_older", CursorAnchorPosition::After),
        ),
        announce(
            "cur_before",
            anchor("msg_prev", CursorAnchorPosition::Before),
        ),
        announce("cur_first", after_prev()),
        announce("cur_second", after_prev()),
    ] {
        sink.capture_session_update("agent_sess_1", &update).await;
    }

    assert_eq!(
        sink.take_turn_anchors("agent_sess_1")
            .await
            .fork_cursor_id
            .as_deref(),
        Some("cur_first")
    );
    assert!(
        sink.take_turn_anchors("agent_sess_1")
            .await
            .fork_cursor_id
            .is_none(),
        "taking clears the slot"
    );
}

#[tokio::test]
async fn a_live_backgrounded_shell_call_becomes_a_task_and_a_replayed_one_does_not() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let state = StateHandle::start(sink_store_with_session(&tempdir)).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let shell_call = |tool_call_id: &str, update: &str| {
        let payload = format!(r#"{{"sessionId":"agent_sess_1","update":{update}}}"#)
            .replace("CALL", tool_call_id);
        let notification: agent_client_protocol::v1::schema::SessionNotification =
            serde_json::from_str(&payload).expect("notification");
        (notification.update, payload)
    };
    let opened = r#"{"sessionUpdate":"tool_call","toolCallId":"CALL","title":"npm run dev","kind":"execute","status":"in_progress","_meta":{"terminal_info":{"terminal_id":"CALL","cwd":"/work"}}}"#;
    let backgrounded = r#"{"sessionUpdate":"tool_call_update","toolCallId":"CALL","status":"completed","_meta":{"acpStack":{"backgrounded":true}}}"#;
    for (tool_call_id, replaying) in [
        ("call_replayed", vec!["agent_sess_1".to_owned()]),
        ("call_live", Vec::new()),
    ] {
        for update in [opened, backgrounded] {
            let (update, payload) = shell_call(tool_call_id, update);
            sink.append_session_update("agent_sess_1", &update, &payload, &replaying)
                .await;
        }
    }
    sink.drain().await;

    let tasks = state
        .read(|store| store.session_background_tasks("sess_local"))
        .await
        .expect("tasks");
    let tasks: Vec<_> = tasks
        .iter()
        .map(|task| {
            (
                task.tool_call_id.as_str(),
                task.title.as_deref(),
                task.cwd.as_deref(),
                task.state.as_str(),
            )
        })
        .collect();
    assert_eq!(
        tasks,
        [("call_live", Some("npm run dev"), Some("/work"), "running")]
    );
}

#[tokio::test]
async fn an_agent_turn_bracket_tracks_the_turn_and_leaves_the_agent_metadata() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};

    let tempdir = tempfile::tempdir().expect("tempdir");
    let state = StateHandle::start(sink_store_with_session(&tempdir)).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let info = |meta: &str| {
        let payload = format!(
            r#"{{"sessionId":"agent_sess_1","update":{{"sessionUpdate":"session_info_update","_meta":{meta}}}}}"#
        );
        let notification: agent_client_protocol::v1::schema::SessionNotification =
            serde_json::from_str(&payload).expect("notification");
        (notification.update, payload)
    };
    let read = || async {
        state
            .read(|store| {
                let session = store.get_session("sess_local")?.expect("session");
                Ok((store.running_work(None)?.agent_turns, session.metadata_json))
            })
            .await
            .expect("read")
    };
    for (meta, turns) in [
        (r#"{"origin":"pi"}"#, 0),
        (r#"{"acpStack":{"agentTurn":{"state":"running"}}}"#, 1),
        (r#"{"acpStack":{"agentTurn":{"state":"ended"}}}"#, 0),
    ] {
        let (update, payload) = info(meta);
        sink.append_session_update("agent_sess_1", &update, &payload, &[])
            .await;
        sink.drain().await;
        let (agent_turns, metadata_json) = read().await;
        assert_eq!(agent_turns, turns, "{meta}");
        let metadata: serde_json::Value = serde_json::from_str(&metadata_json).expect("metadata");
        assert_eq!(metadata["agent_meta"], json(r#"{"origin":"pi"}"#), "{meta}");
    }
}

#[tokio::test]
async fn a_live_plan_records_its_progress_until_an_empty_plan_clears_it() {
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};
    use crate::state::PlanProgress;

    let tempdir = tempfile::tempdir().expect("tempdir");
    let state = StateHandle::start(sink_store_with_session(&tempdir)).expect("start state handle");
    let sink = StateStoreSessionSink::new("target_a".to_owned(), state.clone());
    let entry = |status: &str| {
        format!(r#"{{"content":"{status} step","priority":"medium","status":"{status}"}}"#)
    };
    let without_priority = r#"{"content":"unranked step","status":"pending"}"#;
    let three_steps = format!(
        "[{},{},{},{without_priority}]",
        entry("completed"),
        entry("in_progress"),
        entry("pending")
    );
    let progress = PlanProgress {
        total: 3,
        completed: 1,
        in_progress: 1,
    };
    for (entries, expected) in [(three_steps.as_str(), Some(progress)), ("[]", None)] {
        let payload = format!(
            r#"{{"sessionId":"agent_sess_1","update":{{"sessionUpdate":"plan","entries":{entries}}}}}"#
        );
        let notification: agent_client_protocol::v1::schema::SessionNotification =
            serde_json::from_str(&payload).expect("notification");
        sink.append_session_update("agent_sess_1", &notification.update, &payload, &[])
            .await;
        sink.drain().await;
        let session = state
            .read(|store| store.get_session("sess_local"))
            .await
            .expect("read")
            .expect("session");
        assert_eq!(session.plan_progress, expected, "{entries}");
    }
}

#[tokio::test]
async fn an_announced_child_resolves_once_enqueued_and_streams_into_its_own_log() {
    use crate::runtime::agent::acp_bridge::{AcpPermissionPolicy, NotificationDrain};
    use crate::runtime::agent::acp_codec::{
        enqueue_session_notification, spawn_session_notification_queue,
    };
    use crate::runtime::agent::session_sink::{SessionEventSink, StateStoreSessionSink};
    use agent_client_protocol::v1::schema::SessionNotification;
    use std::sync::Arc;

    let tempdir = tempfile::tempdir().expect("tempdir");
    let state = StateHandle::start(sink_store_with_session(&tempdir)).expect("start state handle");
    let sink: Arc<dyn SessionEventSink> = Arc::new(StateStoreSessionSink::new(
        "target_a".to_owned(),
        state.clone(),
    ));
    let queue = spawn_session_notification_queue(Arc::clone(&sink), AcpPermissionPolicy::Cancel);
    let drain = Arc::new(NotificationDrain::default());
    let parent_chunk: SessionNotification =
        serde_json::from_str(&chunk_payload("before")).expect("parent chunk");
    let announcement: SessionNotification = serde_json::from_str(
        r#"{"sessionId":"agent_sess_1","update":{"sessionUpdate":"subagent_update","sessionId":"agent_child","title":"Explore","capabilities":{"cancel":{}},"state":{"state":"running"}}}"#,
    )
    .expect("announcement");
    enqueue_session_notification(&queue, Arc::clone(&drain), parent_chunk).await;
    enqueue_session_notification(&queue, Arc::clone(&drain), announcement).await;

    // No drain wait here: the child's first request is dispatched right after the
    // announcement is enqueued.
    let child_session_id = sink
        .local_session_id("agent_child")
        .await
        .expect("child resolves");
    let child_chunk: SessionNotification =
        serde_json::from_str(&chunk_payload("from child").replace("agent_sess_1", "agent_child"))
            .expect("child chunk");
    enqueue_session_notification(&queue, Arc::clone(&drain), child_chunk).await;
    drain.wait_idle().await;
    sink.drain().await;

    let (parent_events, child_events, subagent) = state
        .read(move |store| {
            Ok((
                store.query_session_events("sess_local", None, 10)?,
                store.query_session_events(&child_session_id, None, 10)?,
                store.get_subagent(&child_session_id)?,
            ))
        })
        .await
        .expect("read logs");
    let parent_log: Vec<(&str, bool)> = parent_events
        .iter()
        .map(|event| (event.kind.as_str(), event.payload_json.contains("before")))
        .collect();
    assert_eq!(
        parent_log,
        [
            ("session.update", true),
            ("session.update", false),
            ("session.subagent_announced", false)
        ]
    );
    assert_eq!(child_events.len(), 1);
    assert!(child_events[0].payload_json.contains("from child"));
    let subagent = subagent.expect("subagent row");
    assert_eq!(subagent.title.as_deref(), Some("Explore"));
    assert!(subagent.cancel_granted && subagent.state_current);
}
