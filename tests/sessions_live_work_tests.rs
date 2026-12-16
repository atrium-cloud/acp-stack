#![cfg(feature = "test-fixtures")]

//! Work an agent runs outside a client prompt, driven by the placebo the way pi-acp
//! reports it: a shell call moved to the background (`--background-terminal`) and a
//! turn the agent starts itself (`--agent-turn-hold-ms`). A subagent's plan progress
//! (`--subagent-plan`) rides on its own session row.

mod common;

use std::time::Duration;

use common::sessions::{Harness, create_session, http, session_bearer};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

/// Comfortably above the placebo's own delays.
const POLL_BUDGET: Duration = Duration::from_secs(10);
/// Slow enough that polling through the placebo's holds stays inside the harness's per-key
/// rate limit (a burst of 30, refilled at 2 a second).
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const BACKGROUND_EXIT_AFTER_MS: &str = "1500";
const AGENT_TURN_HOLD_MS: &str = "1500";
/// Several of the sink's write batches, so the updates reporting work still wait to be written
/// when the close's answer arrives.
const CLOSE_SESSION_BACKLOG: &str = "512";

#[tokio::test]
async fn a_backgrounded_shell_call_runs_past_the_turn_until_its_exit() {
    let harness = spawn(&[
        "--background-terminal",
        "--background-terminal-exit-after-ms",
        BACKGROUND_EXIT_AFTER_MS,
    ])
    .await;
    let session_id = create_session(&harness).await;
    prompt(&harness, &session_id).await;

    let running = await_background_task(&harness, &session_id, "running").await;
    assert_eq!(
        (&running["title"], &running["cwd"], &running["exit_code"]),
        (&json!("placebo dev server"), &json!("/tmp"), &Value::Null)
    );
    assert_eq!(running_work(&harness).await["background_tasks"], 1);

    let exited = await_background_task(&harness, &session_id, "exited").await;
    assert_eq!(exited["exit_code"], 0);
    assert!(exited["ended_at"].is_string());
    assert_eq!(running_work(&harness).await["background_tasks"], 0);
}

#[tokio::test]
async fn closing_a_session_loses_its_running_background_task() {
    let harness = spawn(&["--background-terminal"]).await;
    let session_id = create_session(&harness).await;
    prompt(&harness, &session_id).await;
    await_background_task(&harness, &session_id, "running").await;

    let close = request(
        &harness,
        Method::DELETE,
        &format!("/v1/sessions/{session_id}"),
    )
    .await;
    assert_eq!(close.status(), StatusCode::OK);
    let closed = body(close).await;
    assert_eq!(closed["data"]["background_tasks"][0]["state"], "lost");
    assert_eq!(running_work(&harness).await["background_tasks"], 0);
}

#[tokio::test]
async fn closing_a_session_ends_the_work_updates_queued_before_its_close_reported() {
    let harness = spawn(&["--close-session-backlog", CLOSE_SESSION_BACKLOG]).await;
    let session_id = create_session(&harness).await;

    let close = request(
        &harness,
        Method::DELETE,
        &format!("/v1/sessions/{session_id}"),
    )
    .await;
    assert_eq!(close.status(), StatusCode::OK);
    let closed = body(close).await;
    assert_eq!(closed["data"]["background_tasks"][0]["state"], "lost");
    let running = running_work(&harness).await;
    assert_eq!(
        (&running["background_tasks"], &running["agent_turns"]),
        (&json!(0), &json!(0))
    );
}

#[tokio::test]
async fn stopping_the_agent_loses_every_running_background_task() {
    let harness = spawn(&["--background-terminal"]).await;
    let session_id = create_session(&harness).await;
    prompt(&harness, &session_id).await;
    await_background_task(&harness, &session_id, "running").await;

    harness.stop_agent().await;
    await_background_task(&harness, &session_id, "lost").await;
}

#[tokio::test]
async fn an_agent_started_turn_reads_working_until_it_ends() {
    let harness = spawn(&["--agent-turn-hold-ms", AGENT_TURN_HOLD_MS]).await;
    let session_id = create_session(&harness).await;
    prompt(&harness, &session_id).await;

    await_status(&harness, &session_id, "working", 1).await;
    await_status(&harness, &session_id, "done", 0).await;
}

#[tokio::test]
async fn a_subagents_plan_progress_follows_its_latest_plan_until_an_empty_one_clears_it() {
    let harness = spawn(&["--announce-subagent", "--subagent-plan"]).await;
    let root = create_session(&harness).await;
    let mut previous_change_seq = 0;
    for expected in [
        json!({ "total": 3, "completed": 0, "in_progress": 1 }),
        json!({ "total": 3, "completed": 2, "in_progress": 1 }),
        Value::Null,
    ] {
        prompt(&harness, &root).await;
        let child = await_subagent_plan(&harness, &root, &expected).await;
        let change_seq = child["change_seq"].as_u64().expect("change_seq");
        assert!(change_seq > previous_change_seq, "{child}");
        previous_change_seq = change_seq;

        let status = body(
            request(
                &harness,
                Method::GET,
                "/v1/sessions/-/status?window=1h&include_subagents=true",
            )
            .await,
        )
        .await;
        let status_row = status["data"]["sessions"]
            .as_array()
            .expect("status sessions")
            .iter()
            .find(|row| row["id"] == child["id"])
            .expect("subagent status row");
        assert_eq!(status_row["plan_progress"], expected);
    }
    let root_session =
        body(request(&harness, Method::GET, &format!("/v1/sessions/{root}")).await).await;
    assert_eq!(root_session["data"]["plan_progress"], Value::Null);
}

async fn spawn(flags: &[&str]) -> Harness {
    Harness::spawn_with(|config| {
        config
            .agent
            .args
            .extend(flags.iter().map(|flag| (*flag).to_owned()));
    })
    .await
}

async fn request(harness: &Harness, method: Method, path: &str) -> reqwest::Response {
    http()
        .request(method, format!("{}{path}", harness.base_url))
        .header("Authorization", session_bearer())
        .json(&json!({}))
        .send()
        .await
        .expect("request")
}

async fn body(response: reqwest::Response) -> Value {
    let status = response.status();
    let text = response.text().await.expect("response body");
    assert!(status.is_success(), "{status}: {text}");
    serde_json::from_str(&text).expect("response json")
}

/// Submit one prompt and wait for its turn to settle.
async fn prompt(harness: &Harness, session_id: &str) {
    let response = http()
        .post(format!(
            "{}/v1/sessions/{session_id}/prompt",
            harness.base_url
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "start the dev server" }))
        .send()
        .await
        .expect("submit prompt");
    assert_eq!(response.status(), StatusCode::OK);
    let prompt_id = body(response).await["data"]["prompt_id"]
        .as_str()
        .expect("prompt id")
        .to_owned();
    let path = format!("/v1/sessions/{session_id}/prompts/{prompt_id}");
    poll(|| async {
        let record = body(request(harness, Method::GET, &path).await).await;
        (record["data"]["status"] == "completed").then_some(())
    })
    .await;
}

/// The session's newest background task, once it reads `state`.
async fn await_background_task(harness: &Harness, session_id: &str, state: &str) -> Value {
    let path = format!("/v1/sessions/{session_id}");
    poll(|| async {
        let session = body(request(harness, Method::GET, &path).await).await;
        let task = session["data"]["background_tasks"][0].clone();
        (task["state"] == state).then_some(task)
    })
    .await
}

/// Wait until the session's status row reads `state` with `agent_turns` running.
async fn await_status(harness: &Harness, session_id: &str, state: &str, agent_turns: u64) {
    poll(|| async {
        let status =
            body(request(harness, Method::GET, "/v1/sessions/-/status?window=1h").await).await;
        let row = status["data"]["sessions"]
            .as_array()
            .expect("status sessions")
            .iter()
            .find(|row| row["id"] == session_id)
            .cloned()?;
        (row["state"] == state && status["data"]["running"]["agent_turns"] == agent_turns)
            .then_some(())
    })
    .await;
}

/// `root`'s subagent as the full session listing shows it, once its `plan_progress` reads
/// `expected`.
async fn await_subagent_plan(harness: &Harness, root: &str, expected: &Value) -> Value {
    poll(|| async {
        let listing =
            body(request(harness, Method::GET, "/v1/sessions?include_subagents=true").await).await;
        let child = listing["data"]["sessions"]
            .as_array()
            .expect("sessions array")
            .iter()
            .find(|session| session["subagent"]["parent_session_id"] == root)
            .cloned()?;
        (child["plan_progress"] == *expected).then_some(child)
    })
    .await
}

async fn running_work(harness: &Harness) -> Value {
    let status = body(request(harness, Method::GET, "/v1/sessions/-/status").await).await;
    status["data"]["running"].clone()
}

async fn poll<T, F, Fut>(mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + POLL_BUDGET;
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition never held"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
