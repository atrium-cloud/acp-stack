use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};

use crate::api::routes::agent::{
    agent_capabilities_handler, agent_config_options_handler, array_agent_capabilities_handler,
    array_status_handler,
};
use crate::api::routes::commands::{
    commands_cancel_handler, commands_get_handler, commands_list_handler, commands_output_handler,
    commands_submit_handler,
};
use crate::api::routes::config::{config_export_handler, config_validate_handler};
use crate::api::routes::deps::{deps_check_handler, deps_get_handler};
use crate::api::routes::installer::installer_runs_handler;
use crate::api::routes::logs::{
    logs_commands_handler, logs_events_handler, logs_permissions_handler, logs_security_handler,
    logs_sessions_handler,
};
use crate::api::routes::metrics::metrics_summary_handler;
use crate::api::routes::permissions::{
    permissions_approve_handler, permissions_deny_handler, permissions_get_handler,
    permissions_pending_handler,
};
use crate::api::routes::providers::{models_handler, providers_handler};
use crate::api::routes::security::security_check_handler;
use crate::api::routes::sessions::{
    sessions_cancel_handler, sessions_change_feed_handler, sessions_changes_handler,
    sessions_close_handler, sessions_commands_handler, sessions_commands_run_handler,
    sessions_config_options_handler, sessions_config_options_set_handler, sessions_create_handler,
    sessions_detach_handler, sessions_events_handler, sessions_fork_handler, sessions_get_handler,
    sessions_list_handler, sessions_load_handler, sessions_native_file_get_handler,
    sessions_native_file_import_handler, sessions_prompt_handler, sessions_prompt_status_handler,
    sessions_resume_handler, sessions_snapshot_handler, sessions_status_handler,
};
use crate::api::routes::skills::{
    skills_catalog_handler, skills_list_handler, skills_source_get_handler,
};
use crate::api::routes::status::{
    health_live_handler, health_ready_handler, status_agent_handler, status_connections_handler,
    status_handler,
};
use crate::api::routes::workspace::{
    files_content_get_handler, files_content_put_handler, files_delete_handler,
    files_download_handler, files_list_handler, files_upload_handler, workspace_metadata_handler,
};
use crate::api::routes::ws::{ws_connections_handler, ws_sessions_handler};
use crate::api::{self, AppState};
use crate::auth::KeyKind;
use crate::config::LocalSessionAuth;
use crate::envelope::ApiError;

/// A mounted session-tier route refused while keyless local access is off, told apart from an
/// unmatched route's `request.not_found`.
const LOCAL_SESSION_ACCESS_DISABLED_CODE: &str = "auth.local_session_access_disabled";
const LOCAL_SESSION_ACCESS_DISABLED_MESSAGE: &str =
    "session-tier routes on the local socket require `[local].session_auth = \"keyless\"`";

/// Build the Axum router the internal local socket serves. Low-risk
/// observability routes are always keyless; session-tier routes 403 unless
/// `[local].session_auth = "keyless"`. Admin routes are NEVER mounted here.
pub fn build_local_router(state: AppState) -> Router {
    let limit = state.max_request_bytes;

    let routes = Router::new()
        .route("/v1/status", get(status_handler))
        .route("/v1/status/agent", get(status_agent_handler))
        .route("/v1/agent/status", get(status_agent_handler))
        .route("/v1/status/connections", get(status_connections_handler))
        .route("/v1/health/live", get(health_live_handler))
        .route("/v1/health/ready", get(health_ready_handler))
        .route("/v1/config/export", get(config_export_handler))
        .route("/v1/config/validate", post(config_validate_handler))
        .route("/v1/agent/capabilities", get(agent_capabilities_handler))
        .route(
            "/v1/agent/config-options",
            get(agent_config_options_handler),
        )
        .route("/v1/agent/skills", get(skills_list_handler))
        .route("/v1/agent/skills/catalog", get(skills_catalog_handler))
        .route("/v1/agent/skills/source", get(skills_source_get_handler))
        .route("/v1/array/status", get(array_status_handler))
        .route(
            "/v1/array/targets/{target_id}/capabilities",
            get(array_agent_capabilities_handler),
        )
        .route("/v1/security/check", get(security_check_handler))
        .route("/v1/logs/events", get(logs_events_handler))
        .route("/v1/logs/commands", get(logs_commands_handler))
        .route("/v1/logs/permissions", get(logs_permissions_handler))
        .route("/v1/logs/security", get(logs_security_handler))
        .route("/v1/logs/sessions", get(logs_sessions_handler))
        .route("/v1/metrics/summary", get(metrics_summary_handler))
        // Mounted for keyless-mode session readers, but deliberately off the
        // always-keyless allowlist.
        .route("/v1/installer/runs", get(installer_runs_handler))
        .route(
            "/v1/sessions",
            get(sessions_list_handler).post(sessions_create_handler),
        )
        .route("/v1/sessions/-/status", get(sessions_status_handler))
        .route("/v1/sessions/-/changes", get(sessions_change_feed_handler))
        .route(
            "/v1/sessions/native-files",
            post(sessions_native_file_import_handler),
        )
        .route(
            "/v1/sessions/{id}",
            get(sessions_get_handler).delete(sessions_close_handler),
        )
        .route("/v1/sessions/{id}/load", post(sessions_load_handler))
        .route(
            "/v1/sessions/{id}/native-file",
            get(sessions_native_file_get_handler),
        )
        .route("/v1/sessions/{id}/resume", post(sessions_resume_handler))
        .route("/v1/sessions/{id}/fork", post(sessions_fork_handler))
        .route("/v1/sessions/{id}/prompt", post(sessions_prompt_handler))
        .route(
            "/v1/sessions/{id}/commands",
            get(sessions_commands_handler).post(sessions_commands_run_handler),
        )
        .route(
            "/v1/sessions/{id}/config-options",
            get(sessions_config_options_handler).post(sessions_config_options_set_handler),
        )
        .route("/v1/sessions/{id}/cancel", post(sessions_cancel_handler))
        .route("/v1/sessions/{id}/detach", post(sessions_detach_handler))
        .route(
            "/v1/sessions/{id}/prompts/{prompt_id}",
            get(sessions_prompt_status_handler),
        )
        .route("/v1/sessions/{id}/events", get(sessions_events_handler))
        .route("/v1/sessions/{id}/changes", get(sessions_changes_handler))
        .route("/v1/sessions/{id}/snapshot", get(sessions_snapshot_handler))
        .route("/v1/workspace", get(workspace_metadata_handler))
        .route(
            "/v1/files",
            get(files_list_handler).delete(files_delete_handler),
        )
        .route(
            "/v1/files/content",
            get(files_content_get_handler).put(files_content_put_handler),
        )
        .route("/v1/files/download", get(files_download_handler))
        .route(
            "/v1/commands",
            get(commands_list_handler).post(commands_submit_handler),
        )
        .route("/v1/commands/{id}", get(commands_get_handler))
        .route("/v1/commands/{id}/output", get(commands_output_handler))
        .route("/v1/commands/{id}/cancel", post(commands_cancel_handler))
        .route("/v1/deps", get(deps_get_handler))
        .route("/v1/deps/check", post(deps_check_handler))
        .route("/v1/providers", get(providers_handler))
        .route("/v1/models", get(models_handler))
        .route("/v1/permissions/pending", get(permissions_pending_handler))
        .route("/v1/permissions/{id}", get(permissions_get_handler))
        .route(
            "/v1/permissions/{id}/approve",
            post(permissions_approve_handler),
        )
        .route("/v1/permissions/{id}/deny", post(permissions_deny_handler))
        .route("/v1/ws/connections", get(ws_connections_handler))
        .route("/v1/ws/sessions", get(ws_sessions_handler))
        .layer(RequestBodyLimitLayer::new(limit))
        .layer(axum::extract::DefaultBodyLimit::disable())
        // Added after the body limit layers, which wrap only earlier routes: an upload streams
        // up to `workspace.max_upload_bytes` and enforces that cap itself.
        .route("/v1/files/upload", post(files_upload_handler))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            enforce_local_session_access,
        ));

    // LAYER ORDER MATTERS: the LAST `.layer` added sees requests first, so
    // `tag_local` must stay outside every layer that reads `KeyKind`, or
    // `KeyKind::Local` is missing when `ensure_envelope` and `log_api_request`
    // inspect the request. The request-id screen and layers stay outermost.
    Router::new()
        .merge(routes)
        .layer(middleware::from_fn(api::log_error_response))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api::log_api_request,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api::track_active_requests,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            api::ensure_envelope,
        ))
        .layer(middleware::from_fn(tag_local))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(middleware::from_fn(api::screen_request_id))
        .with_state(state)
}

/// Stamp every UDS request with `KeyKind::Local` before any handler or
/// downstream middleware (incl. `log_api_request`) inspects extensions.
async fn tag_local(mut req: Request<Body>, next: Next) -> Response {
    req.extensions_mut().insert(KeyKind::Local);
    next.run(req).await
}

async fn enforce_local_session_access(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if is_always_keyless_local_route(req.method(), req.uri().path())
        || state.local_session_auth().await == LocalSessionAuth::Keyless
    {
        return next.run(req).await;
    }
    ApiError::new(
        LOCAL_SESSION_ACCESS_DISABLED_CODE,
        LOCAL_SESSION_ACCESS_DISABLED_MESSAGE,
    )
    .into_response_with(StatusCode::FORBIDDEN)
}

fn is_always_keyless_local_route(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    matches!(
        path,
        "/v1/status"
            | "/v1/status/agent"
            | "/v1/agent/status"
            | "/v1/status/connections"
            | "/v1/health/live"
            | "/v1/health/ready"
            | "/v1/security/check"
            | "/v1/metrics/summary"
            | "/v1/sessions"
            | "/v1/sessions/-/status"
            | "/v1/ws/connections"
            | "/v1/ws/sessions"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    use crate::config::Config;
    use crate::state::StateStore;

    fn test_state() -> AppState {
        test_state_with_session_auth(LocalSessionAuth::SessionKey)
    }

    fn test_state_with_session_auth(session_auth: LocalSessionAuth) -> AppState {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let state_path = tempdir.path().join("state.sqlite");
        let store = StateStore::open(&state_path).expect("state open");
        store.migrate().expect("migrate");
        std::mem::forget(tempdir);
        let mut config = test_config();
        config.local.session_auth = session_auth;
        AppState::new(
            config,
            store,
            "acps_session_local_router".to_owned(),
            "acps_admin_local_router".to_owned(),
        )
        .expect("app state")
    }

    fn test_config() -> Config {
        let toml_text = include_str!("../../tests/fixtures/valid-opencode-stack.toml");
        crate::config::load_config_from_str(toml_text).expect("sample config parses")
    }

    async fn status_for(app: Router, method: Method, uri: &str) -> StatusCode {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request");
        app.oneshot(request).await.expect("response").status()
    }

    #[tokio::test]
    async fn local_router_exposes_keyless_low_risk_views() {
        let app = build_local_router(test_state());
        for (method, uri) in [
            (Method::GET, "/v1/status"),
            (Method::GET, "/v1/status/agent"),
            (Method::GET, "/v1/status/connections"),
            (Method::GET, "/v1/health/live"),
            (Method::GET, "/v1/health/ready"),
            (Method::GET, "/v1/security/check"),
            (Method::GET, "/v1/metrics/summary"),
            (Method::GET, "/v1/sessions"),
            (Method::GET, "/v1/sessions/-/status"),
            (Method::GET, "/v1/ws/connections"),
            (Method::GET, "/v1/ws/sessions"),
        ] {
            let status = status_for(app.clone(), method.clone(), uri).await;
            assert!(
                !matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                ),
                "{method} {uri} returned {status}"
            );
        }
    }

    #[tokio::test]
    async fn local_router_refuses_session_tier_routes_while_keyless_access_is_off() {
        let app = build_local_router(test_state());
        for (method, uri) in [
            (Method::GET, "/v1/config/export"),
            (Method::POST, "/v1/config/validate"),
            // Skill reads are session-gated on UDS, not always-keyless.
            (Method::GET, "/v1/agent/skills"),
            (Method::GET, "/v1/agent/skills/catalog"),
            (Method::GET, "/v1/agent/skills/source?source=anthropic"),
            (Method::GET, "/v1/logs/events"),
            (Method::GET, "/v1/installer/runs"),
            (Method::GET, "/v1/files?path=."),
            (Method::PUT, "/v1/files/content"),
            (Method::GET, "/v1/commands"),
            (Method::POST, "/v1/commands"),
            (Method::POST, "/v1/commands/cmd_1/cancel"),
            (Method::GET, "/v1/permissions/pending"),
            (Method::POST, "/v1/deps/check"),
            (Method::POST, "/v1/sessions"),
            (Method::POST, "/v1/sessions/session_1/prompt"),
            (Method::GET, "/v1/sessions/-/changes"),
            (Method::POST, "/v1/permissions/perm_1/approve"),
        ] {
            let request = Request::builder()
                .method(method.clone())
                .uri(uri)
                .body(Body::empty())
                .expect("request");
            let response = app.clone().oneshot(request).await.expect("response");
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {uri}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            let body: serde_json::Value = serde_json::from_slice(&body).expect("envelope");
            assert_eq!(
                body["error"]["code"], LOCAL_SESSION_ACCESS_DISABLED_CODE,
                "{method} {uri}"
            );
        }
        for (method, uri) in [
            (Method::POST, "/v1/auth/session-key/regenerate"),
            (Method::GET, "/v1/secrets"),
            (Method::POST, "/v1/config/import"),
            (Method::POST, "/v1/deps/apply"),
            (Method::POST, "/v1/ws/connections/disconnect"),
            (Method::POST, "/v1/agent/start"),
        ] {
            let status = status_for(app.clone(), method.clone(), uri).await;
            assert!(
                matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                ),
                "{method} {uri} returned {status}"
            );
        }
    }

    #[tokio::test]
    async fn local_router_exposes_session_tier_http_routes_when_keyless_enabled() {
        let app = build_local_router(test_state_with_session_auth(LocalSessionAuth::Keyless));
        for (method, uri) in [
            (Method::GET, "/v1/config/export"),
            (Method::GET, "/v1/logs/events"),
            (Method::POST, "/v1/deps/check"),
            (Method::GET, "/v1/workspace"),
            (Method::GET, "/v1/permissions/pending"),
            (Method::GET, "/v1/agent/skills"),
            (Method::GET, "/v1/agent/skills/catalog"),
            // An unresolvable source fails fast (400) before any GitHub fetch.
            (Method::GET, "/v1/agent/skills/source?source=nonsense"),
            (Method::POST, "/v1/sessions"),
            (Method::GET, "/v1/sessions/-/changes"),
        ] {
            let status = status_for(app.clone(), method.clone(), uri).await;
            assert!(
                !matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                ),
                "{method} {uri} returned {status}"
            );
        }
    }

    #[tokio::test]
    async fn local_router_keeps_admin_routes_unavailable_when_keyless_enabled() {
        let app = build_local_router(test_state_with_session_auth(LocalSessionAuth::Keyless));
        for (method, uri) in [
            (Method::POST, "/v1/auth/session-key/regenerate"),
            (Method::GET, "/v1/secrets"),
            (Method::POST, "/v1/config/import"),
            (Method::POST, "/v1/deps/apply"),
            (Method::POST, "/v1/ws/connections/disconnect"),
            (Method::POST, "/v1/agent/start"),
            // Skill mutations are admin-tier and never mounted on the UDS.
            (Method::POST, "/v1/agent/skills/add"),
            (Method::POST, "/v1/agent/skills/remove"),
            (Method::POST, "/v1/agent/skills/sources/add"),
            (Method::POST, "/v1/agent/skills/sources/remove"),
        ] {
            let status = status_for(app.clone(), method.clone(), uri).await;
            assert!(
                matches!(
                    status,
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
                ),
                "{method} {uri} returned {status}"
            );
        }
    }
}
