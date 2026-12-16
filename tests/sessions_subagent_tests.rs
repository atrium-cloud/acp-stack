#![cfg(feature = "test-fixtures")]

//! Subagent sessions an agent announces through ACP `subagent_update`, driven by
//! the placebo's `--announce-subagent`: each child streams into its own session,
//! its permission requests reach the operator, the client may not drive it, and
//! closing or deleting the root takes the tree with it.

mod common;

use std::time::Duration;

use common::sessions::{Harness, create_session, http, session_bearer};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

/// Comfortably above the placebo's own delays: a turn that has not settled by
/// then is a real failure, not a slow box.
const POLL_BUDGET: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Well under the supervisor's 20s cancel budget, so a cancel that only returns
/// after the budget expires fails this rather than passing slowly.
const CANCEL_NO_STALL_BUDGET: Duration = Duration::from_secs(10);

#[tokio::test]
async fn a_subagent_streams_into_its_own_session_and_its_permission_reaches_the_operator() {
    let harness = spawn(&["--announce-subagent", "--subagent-permission"]).await;
    let root = create_session(&harness).await;
    let prompt_id = submit_prompt(&harness, &root).await;

    let [child] = await_subagents(&harness, &root).await;
    let permission_id = await_pending_permission(&harness, &child).await;
    assert!(
        session_events(&harness, &child)
            .await
            .iter()
            .any(|event| event["payload_json"]
                .as_str()
                .is_some_and(|payload| payload.contains("subagent-chunk"))),
        "the subagent's chunk lands in its own log"
    );
    let status =
        body(request(&harness, Method::GET, "/v1/sessions/-/status?window=1h").await).await;
    let [row] = status["data"]["sessions"]
        .as_array()
        .expect("status sessions")
        .as_slice()
    else {
        panic!("one root row: {status}");
    };
    assert_eq!(
        (&row["id"], &row["state"], &row["permission"]["session_id"]),
        (&json!(root), &json!("permission_required"), &json!(child)),
        "the root waits on its subagent's request"
    );
    let approve = request(
        &harness,
        Method::POST,
        &format!("/v1/permissions/{permission_id}/approve"),
    )
    .await;
    assert_eq!(approve.status(), StatusCode::OK);

    await_prompt_status(&harness, &root, &prompt_id, "completed").await;
}

#[tokio::test]
async fn listings_show_roots_and_a_parents_subagents_on_request() {
    let harness = spawn(&["--announce-subagent"]).await;
    let root = create_session(&harness).await;
    let prompt_id = submit_prompt(&harness, &root).await;
    await_prompt_status(&harness, &root, &prompt_id, "completed").await;
    let [child] = await_subagents(&harness, &root).await;

    let roots = body(request(&harness, Method::GET, "/v1/sessions").await).await;
    let root_ids: Vec<&str> = roots["data"]["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(
        root_ids.contains(&root.as_str()) && !root_ids.contains(&child.as_str()),
        "{root_ids:?}"
    );

    let children = body(
        request(
            &harness,
            Method::GET,
            &format!("/v1/sessions?parent_session_id={root}"),
        )
        .await,
    )
    .await;
    let [listed] = children["data"]["sessions"]
        .as_array()
        .expect("sessions array")
        .as_slice()
    else {
        panic!("one subagent listed: {children}");
    };
    assert_eq!(listed["id"], child.as_str());
    assert_eq!(
        listed["subagent"],
        json!({
            "parent_session_id": root,
            "root_session_id": root,
            "title": "placebo subagent",
            "description": null,
            "state": { "state": "idle", "stopReason": "end_turn" },
            "state_current": true,
            "can_cancel": true,
        })
    );
    let read = body(request(&harness, Method::GET, &format!("/v1/sessions/{child}")).await).await;
    assert_eq!(read["data"]["subagent"], listed["subagent"]);

    assert_eq!(
        status_states(&harness, "").await,
        [(root.clone(), "done".to_owned())]
    );
    assert_eq!(
        status_states(&harness, &format!("&parent_session_id={root}")).await,
        [(child.clone(), "done".to_owned())]
    );

    let mut every_status = status_states(&harness, "&include_subagents=true").await;
    every_status.sort();
    let mut expected = vec![
        (root.clone(), "done".to_owned()),
        (child.clone(), "done".to_owned()),
    ];
    expected.sort();
    assert_eq!(every_status, expected);
    let every =
        body(request(&harness, Method::GET, "/v1/sessions?include_subagents=true").await).await;
    let mut every_ids: Vec<&str> = every["data"]["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    every_ids.sort_unstable();
    let mut expected_ids = root_ids.clone();
    expected_ids.push(child.as_str());
    expected_ids.sort_unstable();
    assert_eq!(every_ids, expected_ids);
    let narrowed = request(
        &harness,
        Method::GET,
        &format!("/v1/sessions?include_subagents=true&parent_session_id={root}"),
    )
    .await;
    assert_eq!(narrowed.status(), StatusCode::BAD_REQUEST);
}

/// The root's cancel ends the subagent's work without answering its request;
/// once the subagent reports `idle` with `cancelled`, the client settles the
/// request, which is what lets the agent end the root's turn.
#[tokio::test]
async fn cancelling_the_root_settles_the_request_its_cancelled_subagent_left_open() {
    let harness = spawn(&["--announce-subagent", "--subagent-permission"]).await;
    let root = create_session(&harness).await;
    let prompt_id = submit_prompt(&harness, &root).await;
    let [child] = await_subagents(&harness, &root).await;
    let permission_id = await_pending_permission(&harness, &child).await;

    let cancel = tokio::time::timeout(
        CANCEL_NO_STALL_BUDGET,
        request(
            &harness,
            Method::POST,
            &format!("/v1/sessions/{root}/cancel"),
        ),
    )
    .await
    .expect("cancel returned well inside the settle budget");
    assert_eq!(cancel.status(), StatusCode::OK);

    assert_eq!(
        cancel_reasons(&harness, &permission_id).await,
        [json!("subagent-cancelled")]
    );
    let prompt = body(
        request(
            &harness,
            Method::GET,
            &format!("/v1/sessions/{root}/prompts/{prompt_id}"),
        )
        .await,
    )
    .await;
    assert_eq!(prompt["data"]["stop_reason"], "cancelled", "{prompt}");
}

#[tokio::test]
async fn client_mutations_on_a_subagent_session_are_refused() {
    let harness = spawn(&["--announce-subagent", "--subagent-nested"]).await;
    let root = create_session(&harness).await;
    let prompt_id = submit_prompt(&harness, &root).await;
    await_prompt_status(&harness, &root, &prompt_id, "completed").await;
    let [child] = subagents_of(&harness, &root).await;
    let [grandchild] = subagents_of(&harness, &child).await;

    let read = request(&harness, Method::GET, &format!("/v1/sessions/{child}")).await;
    assert_eq!(read.status(), StatusCode::OK);
    // The agent granted no cancel for the grandchild.
    let cancel = request(
        &harness,
        Method::POST,
        &format!("/v1/sessions/{grandchild}/cancel"),
    )
    .await;
    assert_eq!(cancel.status(), StatusCode::CONFLICT);
    assert_eq!(
        body(cancel).await["error"]["code"],
        "session.subagent_cancel_unavailable"
    );
    for (method, route, payload) in [
        (Method::POST, "/prompt", json!({ "prompt": "hello" })),
        (Method::POST, "/commands", json!({ "command": "review" })),
        (Method::POST, "/load", json!({})),
        (Method::POST, "/resume", json!({})),
        (Method::POST, "/fork", json!({})),
        (
            Method::POST,
            "/config-options",
            json!({ "config_id": "model", "value": "other" }),
        ),
        (Method::POST, "/delete", json!({})),
        (Method::DELETE, "", json!({})),
    ] {
        let response = http()
            .request(
                method.clone(),
                format!("{}/v1/sessions/{child}{route}", harness.base_url),
            )
            .header("Authorization", session_bearer())
            .json(&payload)
            .send()
            .await
            .expect("mutation request");
        assert_eq!(response.status(), StatusCode::CONFLICT, "{method} {route}");
        let error = body(response).await;
        assert_eq!(
            error["error"]["code"], "session.subagent_restricted",
            "{method} {route}: {error}"
        );
    }
}

/// A cancel the agent granted goes to the subagent alone: its request is answered
/// at once, it reports its work cancelled, and the root's turn goes on.
#[tokio::test]
async fn a_granted_subagent_cancel_reaches_the_agent_and_settles_its_request() {
    let harness = spawn(&["--announce-subagent", "--subagent-permission"]).await;
    let root = create_session(&harness).await;
    let prompt_id = submit_prompt(&harness, &root).await;
    let [child] = await_subagents(&harness, &root).await;
    let permission_id = await_pending_permission(&harness, &child).await;

    let cancel = request(
        &harness,
        Method::POST,
        &format!("/v1/sessions/{child}/cancel"),
    )
    .await;
    assert_eq!(cancel.status(), StatusCode::OK);

    // Settled by the cancel itself, ahead of the subagent's own cancelled report.
    assert_eq!(
        cancel_reasons(&harness, &permission_id).await,
        [json!("session-cancelled")]
    );
    await_prompt_status(&harness, &root, &prompt_id, "completed").await;
    let read = body(request(&harness, Method::GET, &format!("/v1/sessions/{child}")).await).await;
    assert_eq!(
        read["data"]["subagent"]["state"],
        json!({ "state": "idle", "stopReason": "cancelled" })
    );
    assert!(
        session_events(&harness, &child)
            .await
            .iter()
            .any(|event| event["kind"] == "session.cancel_requested")
    );
}

/// Snapshots the agent replays before answering `session/load` are history: the
/// replayed cancel grant authorizes nothing, and the state and grants the agent
/// reports after the answer are current.
#[tokio::test]
async fn a_loaded_roots_replayed_subagent_grant_authorizes_nothing() {
    let harness = spawn(&["--subagent-load-replay", "--announce-subagent"]).await;
    let root = create_session(&harness).await;

    let load = request(&harness, Method::POST, &format!("/v1/sessions/{root}/load")).await;
    assert_eq!(load.status(), StatusCode::OK);

    let [child] = await_subagents(&harness, &root).await;
    let deadline = tokio::time::Instant::now() + POLL_BUDGET;
    let subagent = loop {
        let read =
            body(request(&harness, Method::GET, &format!("/v1/sessions/{child}")).await).await;
        if read["data"]["subagent"]["state_current"] == true {
            break read["data"]["subagent"].clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the post-load state never arrived: {read}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    };
    assert_eq!(
        (&subagent["state"], &subagent["can_cancel"]),
        (
            &json!({ "state": "idle", "stopReason": "end_turn" }),
            &json!(false)
        )
    );
    let cancel_path = format!("/v1/sessions/{child}/cancel");
    let cancel = request(&harness, Method::POST, &cancel_path).await;
    assert_eq!(cancel.status(), StatusCode::CONFLICT);

    // A turn on the loaded root re-grants cancel for the same subagent, live.
    let prompt_id = submit_prompt(&harness, &root).await;
    await_prompt_status(&harness, &root, &prompt_id, "completed").await;
    let cancel = request(&harness, Method::POST, &cancel_path).await;
    assert_eq!(cancel.status(), StatusCode::OK);
}

/// A grant the agent reports while resuming without replay is current, but the cancel it
/// allows waits for the resume to succeed.
#[tokio::test]
async fn a_subagent_grant_reported_during_a_resume_waits_for_its_success() {
    let harness = spawn(&["--subagent-resume-grant"]).await;
    let root = create_session(&harness).await;
    let resume = request(
        &harness,
        Method::POST,
        &format!("/v1/sessions/{root}/resume"),
    )
    .await;
    assert_eq!(resume.status(), StatusCode::OK);
    let [child] = await_subagents(&harness, &root).await;
    let cancel = request(
        &harness,
        Method::POST,
        &format!("/v1/sessions/{child}/cancel"),
    )
    .await;
    assert_eq!(cancel.status(), StatusCode::OK);

    let marker_dir = tempfile::tempdir().expect("marker tempdir");
    let marker = marker_dir
        .path()
        .join("resume-parked")
        .to_string_lossy()
        .into_owned();
    let harness = spawn(&[
        "--subagent-resume-grant",
        "--session-resume-stall-marker",
        &marker,
    ])
    .await;
    let root = create_session(&harness).await;
    let parked_resume = tokio::spawn({
        let base_url = harness.base_url.clone();
        let root = root.clone();
        async move {
            http()
                .post(format!("{base_url}/v1/sessions/{root}/resume"))
                .header("Authorization", session_bearer())
                .json(&json!({}))
                .send()
                .await
        }
    });
    // The announcement carrying the grant is what creates the subagent's row.
    let [child] = await_subagents(&harness, &root).await;
    let cancel = request(
        &harness,
        Method::POST,
        &format!("/v1/sessions/{child}/cancel"),
    )
    .await;
    assert_eq!(cancel.status(), StatusCode::CONFLICT);
    assert_eq!(
        body(cancel).await["error"]["code"],
        "session.subagent_cancel_unavailable"
    );
    assert!(
        !parked_resume.is_finished(),
        "the resume must still be in flight"
    );
}

#[tokio::test]
async fn closing_and_deleting_the_root_take_its_subagents_with_it() {
    let harness = spawn(&["--announce-subagent", "--subagent-nested"]).await;
    let root = create_session(&harness).await;
    let prompt_id = submit_prompt(&harness, &root).await;
    await_prompt_status(&harness, &root, &prompt_id, "completed").await;
    let tree: [String; 2] = await_subagents(&harness, &root).await;

    let close = request(&harness, Method::DELETE, &format!("/v1/sessions/{root}")).await;
    assert_eq!(close.status(), StatusCode::OK);
    for id in &tree {
        let session =
            body(request(&harness, Method::GET, &format!("/v1/sessions/{id}")).await).await;
        assert_eq!(session["data"]["status"], "closed", "{session}");
    }

    let delete = body(
        request(
            &harness,
            Method::POST,
            &format!("/v1/sessions/{root}/delete"),
        )
        .await,
    )
    .await;
    assert_eq!(delete["data"]["deleted"], true, "{delete}");
    for id in &tree {
        let gone = request(&harness, Method::GET, &format!("/v1/sessions/{id}")).await;
        assert_eq!(gone.status(), StatusCode::GONE, "{id}");
    }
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
    response.json().await.expect("response json")
}

async fn submit_prompt(harness: &Harness, session_id: &str) -> String {
    let response = http()
        .post(format!(
            "{}/v1/sessions/{session_id}/prompt",
            harness.base_url
        ))
        .header("Authorization", session_bearer())
        .json(&json!({ "prompt": "delegate this" }))
        .send()
        .await
        .expect("submit prompt");
    assert_eq!(response.status(), StatusCode::OK);
    body(response).await["data"]["prompt_id"]
        .as_str()
        .expect("prompt id")
        .to_owned()
}

/// Ids of `parent`'s direct subagents, as `GET /v1/sessions?parent_session_id=` lists them.
async fn subagents_of<const N: usize>(harness: &Harness, parent: &str) -> [String; N] {
    let listed = body(
        request(
            harness,
            Method::GET,
            &format!("/v1/sessions?range=all&parent_session_id={parent}"),
        )
        .await,
    )
    .await;
    let ids: Vec<String> = listed["data"]["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|session| session["id"].as_str().expect("id").to_owned())
        .collect();
    <[String; N]>::try_from(ids).unwrap_or_else(|ids| panic!("`{parent}` lists {ids:?}"))
}

/// Local ids of the subagents in the tree `root` heads, once there are `N`.
async fn await_subagents<const N: usize>(harness: &Harness, root: &str) -> [String; N] {
    let deadline = tokio::time::Instant::now() + POLL_BUDGET;
    loop {
        let lookup_root = root.to_owned();
        let ids: Vec<String> = harness
            .state
            .read(move |store| store.subagent_sessions(&lookup_root))
            .await
            .expect("subagent sessions")
            .into_iter()
            .map(|session| session.id)
            .collect();
        if let Ok(ids) = <[String; N]>::try_from(ids) {
            return ids;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "`{root}` never announced {N} subagents"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn await_pending_permission(harness: &Harness, subject_id: &str) -> String {
    let deadline = tokio::time::Instant::now() + POLL_BUDGET;
    loop {
        let pending = body(request(harness, Method::GET, "/v1/permissions/pending").await).await;
        if let Some(row) = pending["data"]["permissions"]
            .as_array()
            .expect("permissions array")
            .iter()
            .find(|row| row["source"] == "acp" && row["subject_id"].as_str() == Some(subject_id))
        {
            return row["id"].as_str().expect("permission id").to_owned();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no pending permission for `{subject_id}`"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Decision reasons of the `permission.cancelled` events that settled `permission_id`.
async fn cancel_reasons(harness: &Harness, permission_id: &str) -> Vec<Value> {
    let cancelled = body(
        request(
            harness,
            Method::GET,
            "/v1/logs/permissions?kind=permission.cancelled",
        )
        .await,
    )
    .await;
    cancelled["data"]["events"]
        .as_array()
        .expect("events array")
        .iter()
        .map(|event| {
            serde_json::from_str::<Value>(event["payload_json"].as_str().expect("payload"))
                .expect("payload json")
        })
        .filter(|payload| payload["permission_id"] == permission_id)
        .map(|payload| payload["reason"].clone())
        .collect()
}

/// `(id, state)` of each row `GET /v1/sessions/-/status` returns with `query` appended.
async fn status_states(harness: &Harness, query: &str) -> Vec<(String, String)> {
    let status = body(
        request(
            harness,
            Method::GET,
            &format!("/v1/sessions/-/status?window=1h{query}"),
        )
        .await,
    )
    .await;
    status["data"]["sessions"]
        .as_array()
        .expect("status sessions")
        .iter()
        .map(|row| {
            (
                row["id"].as_str().expect("id").to_owned(),
                row["state"].as_str().expect("state").to_owned(),
            )
        })
        .collect()
}

async fn session_events(harness: &Harness, session_id: &str) -> Vec<Value> {
    body(
        request(
            harness,
            Method::GET,
            &format!("/v1/sessions/{session_id}/events"),
        )
        .await,
    )
    .await["data"]["events"]
        .as_array()
        .expect("events array")
        .clone()
}

async fn await_prompt_status(harness: &Harness, session_id: &str, prompt_id: &str, want: &str) {
    let deadline = tokio::time::Instant::now() + POLL_BUDGET;
    loop {
        let record = body(
            request(
                harness,
                Method::GET,
                &format!("/v1/sessions/{session_id}/prompts/{prompt_id}"),
            )
            .await,
        )
        .await;
        if record["data"]["status"] == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "prompt `{prompt_id}` never reached `{want}`: {record}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
