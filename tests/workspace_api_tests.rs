use std::path::PathBuf;

use acp_stack::api::{self, AppState};
use acp_stack::config::{Config, load_config_from_str};
use acp_stack::state::{StateHandle, StateStore};
use reqwest::StatusCode;
use serde_json::Value;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const SESSION_KEY: &str = "acps_session_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ADMIN_KEY: &str = "acps_admin_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Harness {
    base_url: String,
    workspace_root: PathBuf,
    uploads_root: PathBuf,
    _state: StateHandle,
    join: JoinHandle<acp_stack::error::Result<()>>,
    _workspace_tempdir: TempDir,
    _state_tempdir: TempDir,
}

impl Harness {
    async fn spawn() -> Self {
        Self::spawn_with(|_| {}).await
    }

    async fn spawn_with(configure: impl FnOnce(&mut Config)) -> Self {
        let workspace_tempdir = tempfile::tempdir().expect("workspace tempdir");
        let workspace_root = workspace_tempdir.path().to_path_buf();
        let uploads_root = workspace_root.join("uploads");
        std::fs::create_dir(&uploads_root).expect("uploads dir");

        let mut config = test_config();
        config.workspace.root = workspace_root.to_string_lossy().into_owned();
        config.workspace.uploads = uploads_root.to_string_lossy().into_owned();
        configure(&mut config);

        let state_tempdir = tempfile::tempdir().expect("state tempdir");
        let state_path = state_tempdir.path().join("state.sqlite");
        let store = StateStore::open(&state_path).expect("state open");
        store.migrate().expect("migrate");

        let app_state = AppState::new(config, store, SESSION_KEY.to_owned(), ADMIN_KEY.to_owned())
            .expect("app state");
        let state = app_state.state.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let local = listener.local_addr().expect("local addr");
        let join = tokio::spawn(async move { api::serve(app_state, listener).await });

        Self {
            base_url: format!("http://{local}"),
            workspace_root,
            uploads_root,
            _state: state,
            join,
            _workspace_tempdir: workspace_tempdir,
            _state_tempdir: state_tempdir,
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.join.abort();
    }
}

fn test_config() -> Config {
    let toml_text = include_str!("fixtures/valid-placebo-stack.toml");
    load_config_from_str(toml_text).expect("config parses")
}

fn session_client() -> reqwest::Client {
    reqwest::Client::new()
}

fn auth(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {SESSION_KEY}"),
    )
}

#[tokio::test]
async fn workspace_metadata_returns_configured_roots() {
    let harness = Harness::spawn().await;
    let client = session_client();

    let response = auth(client.get(format!("{}/v1/workspace", harness.base_url)))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["ok"], true);
    assert_eq!(
        body["data"]["root"],
        harness.workspace_root.to_string_lossy().as_ref()
    );
    assert_eq!(body["data"]["uploads_path"], "uploads");
    assert_eq!(body["data"]["default_shell"], "/bin/bash");
    assert_eq!(body["data"]["max_file_bytes"], 8_388_608);
    assert_eq!(body["data"]["max_upload_bytes"], 1_073_741_824);
}

#[tokio::test]
async fn lists_directory_contents() {
    let harness = Harness::spawn().await;
    std::fs::write(harness.workspace_root.join("zzz.txt"), b"").expect("write zzz");
    std::fs::write(harness.workspace_root.join("aaa.txt"), b"hi").expect("write aaa");
    std::fs::create_dir(harness.workspace_root.join("subdir")).expect("mkdir");

    let response = auth(session_client().get(format!("{}/v1/files?path=", harness.base_url)))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    let names: Vec<&str> = body["data"]["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    // uploads dir is created by the harness, plus the three new entries.
    assert_eq!(names, vec!["subdir", "uploads", "aaa.txt", "zzz.txt"]);
}

#[tokio::test]
async fn reads_text_file_as_utf8() {
    let harness = Harness::spawn().await;
    std::fs::write(harness.workspace_root.join("hello.md"), b"# Hi").expect("write");

    let response = auth(session_client().get(format!(
        "{}/v1/files/content?path=hello.md",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["data"]["encoding"], "utf8");
    assert_eq!(body["data"]["content"], "# Hi");
    assert_eq!(body["data"]["size"], 4);
}

#[tokio::test]
async fn reads_binary_file_as_base64() {
    let harness = Harness::spawn().await;
    // 0xFF 0xFE is not valid UTF-8.
    std::fs::write(
        harness.workspace_root.join("blob.bin"),
        [0xFFu8, 0xFE, 0x00],
    )
    .expect("write");

    let response = auth(session_client().get(format!(
        "{}/v1/files/content?path=blob.bin",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["data"]["encoding"], "base64");
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(body["data"]["content"].as_str().expect("content str"))
        .expect("decode");
    assert_eq!(decoded, vec![0xFFu8, 0xFE, 0x00]);
}

#[tokio::test]
async fn reads_above_limit_returns_too_large() {
    let harness = Harness::spawn().await;
    let big_path = harness.workspace_root.join("big.bin");
    // 8 MiB + 1 byte
    std::fs::write(&big_path, vec![0u8; 8 * 1024 * 1024 + 1]).expect("write big");

    let response = auth(session_client().get(format!(
        "{}/v1/files/content?path=big.bin",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.too_large");
}

#[tokio::test]
async fn read_missing_returns_not_found() {
    let harness = Harness::spawn().await;
    let response = auth(session_client().get(format!(
        "{}/v1/files/content?path=absent.md",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.not_found");
}

#[tokio::test]
async fn missing_workspace_root_returns_not_found_for_file_operations() {
    let harness = Harness::spawn().await;
    std::fs::remove_dir_all(&harness.workspace_root).expect("remove workspace root");
    let client = session_client();

    let list_response = auth(client.get(format!("{}/v1/files?path=.", harness.base_url)))
        .send()
        .await
        .expect("list send");
    assert_eq!(list_response.status(), StatusCode::NOT_FOUND);
    let list_body: Value = list_response.json().await.expect("list json");
    assert_eq!(list_body["error"]["code"], "workspace.not_found");

    let read_response = auth(client.get(format!(
        "{}/v1/files/content?path=notes/x.txt",
        harness.base_url
    )))
    .send()
    .await
    .expect("read send");
    assert_eq!(read_response.status(), StatusCode::NOT_FOUND);
    let read_body: Value = read_response.json().await.expect("read json");
    assert_eq!(read_body["error"]["code"], "workspace.not_found");

    let write_response = auth(client.put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "notes/x.txt",
            "encoding": "utf8",
            "content": "hello"
        }))
        .send()
        .await
        .expect("write send");
    assert_eq!(write_response.status(), StatusCode::NOT_FOUND);
    let write_body: Value = write_response.json().await.expect("write json");
    assert_eq!(write_body["error"]["code"], "workspace.not_found");
}

#[tokio::test]
async fn download_streams_bytes_with_disposition_header() {
    let harness = Harness::spawn().await;
    let bytes = vec![1u8, 2, 3, 4, 5];
    std::fs::write(harness.workspace_root.join("data.bin"), &bytes).expect("write");

    let response = auth(session_client().get(format!(
        "{}/v1/files/download?path=data.bin",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let disposition = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .expect("content-disposition")
        .to_str()
        .expect("ascii")
        .to_owned();
    assert!(
        disposition.contains("attachment") && disposition.contains("data.bin"),
        "got: {disposition}"
    );
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .expect("content-type")
        .to_str()
        .expect("ascii")
        .to_owned();
    assert_eq!(content_type, "application/octet-stream");
    let length: u64 = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .expect("content-length")
        .to_str()
        .expect("ascii")
        .parse()
        .expect("parse");
    assert_eq!(length, 5);
    let body = response.bytes().await.expect("body");
    assert_eq!(body.as_ref(), bytes.as_slice());
}

#[tokio::test]
async fn download_above_limit_streams_the_full_file() {
    let harness = Harness::spawn().await;
    // 8 MiB + 1 byte, one past `workspace.max_file_bytes` in the fixture.
    let bytes: Vec<u8> = (0..8 * 1024 * 1024 + 1)
        .map(|index: usize| (index % 251) as u8)
        .collect();
    std::fs::write(harness.workspace_root.join("over.bin"), &bytes).expect("write");

    let response = auth(session_client().get(format!(
        "{}/v1/files/download?path=over.bin",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let length: u64 = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .expect("content-length")
        .to_str()
        .expect("ascii")
        .parse()
        .expect("parse");
    assert_eq!(length, bytes.len() as u64);
    let body = response.bytes().await.expect("body");
    assert!(body.as_ref() == bytes.as_slice(), "downloaded bytes differ");
}

#[tokio::test]
async fn download_of_an_empty_file_has_zero_length() {
    let harness = Harness::spawn().await;
    std::fs::write(harness.workspace_root.join("empty.bin"), b"").expect("write");

    let response = auth(session_client().get(format!(
        "{}/v1/files/download?path=empty.bin",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .expect("content-length"),
        "0"
    );
    assert!(response.bytes().await.expect("body").is_empty());
}

#[tokio::test]
async fn download_rejects_path_traversal() {
    let harness = Harness::spawn().await;
    let response = auth(session_client().get(format!(
        "{}/v1/files/download?path=../etc/passwd",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.path_invalid");
}

#[cfg(unix)]
#[tokio::test]
async fn download_rejects_symlink_escape() {
    use std::os::unix::fs::symlink;

    let harness = Harness::spawn().await;
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_target = outside.path().join("leak");
    std::fs::write(&outside_target, b"leak").expect("write outside");
    symlink(&outside_target, harness.workspace_root.join("escape")).expect("symlink");

    let response = auth(session_client().get(format!(
        "{}/v1/files/download?path=escape",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.symlink_escape");
}

#[tokio::test]
async fn download_missing_returns_not_found() {
    let harness = Harness::spawn().await;
    let response = auth(session_client().get(format!(
        "{}/v1/files/download?path=absent.bin",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.not_found");
}

#[tokio::test]
async fn rejects_path_traversal_on_read() {
    let harness = Harness::spawn().await;
    let response = auth(session_client().get(format!(
        "{}/v1/files/content?path=../etc/passwd",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.path_invalid");
}

#[tokio::test]
async fn rejects_absolute_path_outside_root() {
    let harness = Harness::spawn().await;
    let response = auth(session_client().get(format!(
        "{}/v1/files/content?path=/etc/passwd",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.path_invalid");
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_symlink_escape_on_read() {
    use std::os::unix::fs::symlink;

    let harness = Harness::spawn().await;
    let outside = tempfile::tempdir().expect("outside tempdir");
    let outside_target = outside.path().join("leak");
    std::fs::write(&outside_target, b"leak").expect("write outside");
    symlink(&outside_target, harness.workspace_root.join("escape")).expect("symlink");

    let response =
        auth(session_client().get(format!("{}/v1/files/content?path=escape", harness.base_url)))
            .send()
            .await
            .expect("send");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.symlink_escape");
}

#[tokio::test]
async fn rejects_admin_key_on_workspace_routes() {
    let harness = Harness::spawn().await;
    let response = session_client()
        .get(format!("{}/v1/workspace", harness.base_url))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {ADMIN_KEY}"),
        )
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "auth.wrong_kind");
}

#[tokio::test]
async fn writes_file_atomically_with_utf8_content() {
    let harness = Harness::spawn().await;
    let body = serde_json::json!({
        "path": "note.md",
        "encoding": "utf8",
        "content": "# Hello"
    });

    let response = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&body)
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let envelope: Value = response.json().await.expect("json");
    assert_eq!(envelope["data"]["path"], "note.md");
    assert_eq!(envelope["data"]["size"], 7);

    let on_disk = std::fs::read(harness.workspace_root.join("note.md")).expect("read");
    assert_eq!(on_disk, b"# Hello");

    let response = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "note.md",
            "encoding": "utf8",
            "content": "# Updated content"
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let on_disk = std::fs::read(harness.workspace_root.join("note.md")).expect("read");
    assert_eq!(on_disk, b"# Updated content");

    let leftover: Vec<_> = std::fs::read_dir(&harness.workspace_root)
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name() != "note.md" && e.file_name() != "uploads")
        .collect();
    assert!(leftover.is_empty(), "leftover: {leftover:?}");
}

#[tokio::test]
async fn writes_with_base64_encoding() {
    let harness = Harness::spawn().await;
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode([0xDEu8, 0xAD, 0xBE, 0xEF]);

    let response = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "blob.bin",
            "encoding": "base64",
            "content": encoded
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let on_disk = std::fs::read(harness.workspace_root.join("blob.bin")).expect("read");
    assert_eq!(on_disk, vec![0xDEu8, 0xAD, 0xBE, 0xEF]);
}

#[tokio::test]
async fn write_above_limit_returns_too_large() {
    let harness = Harness::spawn().await;
    let big_text = "x".repeat(8 * 1024 * 1024 + 1);
    let response = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "big.txt",
            "encoding": "utf8",
            "content": big_text
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.too_large");
}

#[tokio::test]
async fn write_rejects_invalid_encoding() {
    let harness = Harness::spawn().await;
    let response = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "note.md",
            "encoding": "rot13",
            "content": "abc"
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.encoding_invalid");
}

#[tokio::test]
async fn write_to_missing_parent_returns_clear_not_found() {
    let harness = Harness::spawn().await;
    let response = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "missing/notes/x.txt",
            "encoding": "utf8",
            "content": "hello"
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.not_found");
    assert_eq!(
        body["error"]["message"],
        "workspace parent directory for `missing/notes/x.txt` was not found"
    );
}

async fn upload(harness: &Harness, path: &str, content: &[u8]) -> reqwest::Response {
    let url = reqwest::Url::parse_with_params(
        &format!("{}/v1/files/upload", harness.base_url),
        &[("path", path)],
    )
    .expect("upload url");
    auth(session_client().post(url))
        .body(content.to_vec())
        .send()
        .await
        .expect("send")
}

async fn uploaded_path(response: reqwest::Response) -> String {
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    body["data"]["path"].as_str().expect("path").to_owned()
}

fn entry_names(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("read_dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

async fn wait_until(condition: impl Fn() -> bool) {
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);
    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
    tokio::time::timeout(DEADLINE, async {
        while !condition() {
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("condition met before the deadline");
}

#[tokio::test]
async fn upload_creates_missing_folders() {
    let harness = Harness::spawn().await;
    let content = b"a,b\n1,2\n";

    let response = upload(&harness, "reports/2026/data.csv", content).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["data"]["path"], "reports/2026/data.csv");
    assert_eq!(body["data"]["size"], content.len());
    assert!(body["data"]["modified"].is_string());
    assert_eq!(
        std::fs::read(harness.workspace_root.join("reports/2026/data.csv")).expect("read"),
        content
    );
}

#[tokio::test]
async fn upload_takes_the_next_free_numbered_name() {
    let harness = Harness::spawn().await;
    std::fs::write(harness.workspace_root.join("data.csv"), b"first").expect("first");

    for expected in ["data (2).csv", "data (3).csv"] {
        assert_eq!(
            uploaded_path(upload(&harness, "data.csv", b"again").await).await,
            expected
        );
    }
    for expected in ["notes", "notes (2)"] {
        assert_eq!(
            uploaded_path(upload(&harness, "notes", b"text").await).await,
            expected
        );
    }
    assert_eq!(
        std::fs::read(harness.workspace_root.join("data.csv")).expect("first"),
        b"first"
    );
    assert_eq!(
        std::fs::read(harness.workspace_root.join("data (3).csv")).expect("third"),
        b"again"
    );
}

#[tokio::test]
async fn upload_refuses_paths_outside_the_workspace() {
    let harness = Harness::spawn().await;
    for path in ["../outside.bin", "/tmp/outside.bin"] {
        let response = upload(&harness, path, b"x").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "workspace.path_invalid", "{path}");
    }
}

#[tokio::test]
async fn upload_refuses_a_path_ending_in_a_slash() {
    let harness = Harness::spawn().await;
    for path in ["uploads/", "reports/"] {
        let response = upload(&harness, path, b"x").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        let body: Value = response.json().await.expect("json");
        assert_eq!(body["error"]["code"], "workspace.path_invalid", "{path}");
    }
    assert_eq!(entry_names(&harness.workspace_root), ["uploads"]);
}

#[tokio::test]
async fn upload_is_exempt_from_the_request_limit() {
    const REQUEST_LIMIT_BYTES: u64 = 1024;
    // Past axum's 2 MiB per-extractor default as well as the configured limit.
    const UPLOAD_BYTES: usize = 3 * 1024 * 1024;
    let harness = Harness::spawn_with(|config| {
        config.api.max_request_bytes = REQUEST_LIMIT_BYTES;
        config.security.http.max_request_bytes = REQUEST_LIMIT_BYTES;
    })
    .await;
    let content: Vec<u8> = (0..UPLOAD_BYTES).map(|index| (index % 251) as u8).collect();

    assert_eq!(
        uploaded_path(upload(&harness, "large.bin", &content).await).await,
        "large.bin"
    );
    assert_eq!(
        std::fs::read(harness.workspace_root.join("large.bin")).expect("read"),
        content
    );

    let refused = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "large.txt",
            "encoding": "utf8",
            "content": "x".repeat(4 * REQUEST_LIMIT_BYTES as usize)
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body: Value = refused.json().await.expect("json");
    assert_eq!(body["error"]["code"], "request.too_large");
}

/// Send `request` as raw bytes, for framing reqwest does not offer, and return the response text
/// once it holds `expected`.
async fn raw_response(harness: &Harness, request: &[u8], expected: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const READ_CHUNK_BYTES: usize = 4096;
    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
    let address = harness.base_url.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    stream.write_all(request).await.expect("write request");
    let mut response = Vec::new();
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    tokio::time::timeout(DEADLINE, async {
        while !String::from_utf8_lossy(&response).contains(expected) {
            let read = stream.read(&mut chunk).await.expect("read");
            assert_ne!(
                read, 0,
                "connection closed before the response held `{expected}`"
            );
            response.extend_from_slice(&chunk[..read]);
        }
    })
    .await
    .expect("response before the deadline");
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn upload_declaring_a_length_past_its_cap_creates_nothing() {
    const UPLOAD_CAP_BYTES: u64 = 1024;
    let harness = Harness::spawn_with(|config| {
        config.workspace.max_upload_bytes = Some(UPLOAD_CAP_BYTES);
    })
    .await;

    // No body follows the head: the refusal comes from the declared length alone.
    let head = format!(
        "POST /v1/files/upload?path=reports/over.bin HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {SESSION_KEY}\r\nContent-Length: {}\r\n\r\n",
        UPLOAD_CAP_BYTES + 1
    );
    let response = raw_response(&harness, head.as_bytes(), "workspace.too_large").await;
    assert!(response.starts_with("HTTP/1.1 413 "), "{response}");
    assert_eq!(entry_names(&harness.workspace_root), ["uploads"]);
}

#[tokio::test]
async fn upload_of_undeclared_length_past_its_cap_leaves_nothing_behind() {
    // Large enough that the body arrives in several chunks before one crosses the cap.
    const UPLOAD_CAP_BYTES: usize = 1024 * 1024;
    let harness = Harness::spawn_with(|config| {
        config.workspace.max_upload_bytes = Some(UPLOAD_CAP_BYTES as u64);
    })
    .await;

    let over_cap = UPLOAD_CAP_BYTES + 1;
    let mut request = format!(
        "POST /v1/files/upload?path=over.bin HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {SESSION_KEY}\r\nTransfer-Encoding: chunked\r\n\r\n{over_cap:x}\r\n"
    )
    .into_bytes();
    request.extend(std::iter::repeat_n(0u8, over_cap));
    request.extend_from_slice(b"\r\n0\r\n\r\n");
    let response = raw_response(&harness, &request, "workspace.too_large").await;
    assert!(response.starts_with("HTTP/1.1 413 "), "{response}");
    assert_eq!(entry_names(&harness.workspace_root), ["uploads"]);
}

#[tokio::test]
async fn a_dropped_upload_leaves_nothing_behind() {
    use tokio::io::AsyncWriteExt;

    const DECLARED_BYTES: usize = 1024;
    let harness = Harness::spawn().await;
    let address = harness.base_url.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let head = format!(
        "POST /v1/files/upload?path=partial.bin HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {SESSION_KEY}\r\nContent-Length: {DECLARED_BYTES}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.expect("write head");
    stream
        .write_all(&[0u8; DECLARED_BYTES / 2])
        .await
        .expect("write half the body");

    let root = harness.workspace_root.clone();
    wait_until(|| entry_names(&root).len() == 2).await;
    drop(stream);
    wait_until(|| entry_names(&root) == ["uploads"]).await;
}

#[tokio::test]
async fn delete_removes_file() {
    let harness = Harness::spawn().await;
    std::fs::write(harness.workspace_root.join("temp.txt"), b"bye").expect("write");

    let response =
        auth(session_client().delete(format!("{}/v1/files?path=temp.txt", harness.base_url)))
            .send()
            .await
            .expect("send");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["data"]["deleted"], true);
    assert!(!harness.workspace_root.join("temp.txt").exists());
}

#[tokio::test]
async fn delete_refuses_directory() {
    let harness = Harness::spawn().await;
    std::fs::create_dir(harness.workspace_root.join("scratch")).expect("mkdir");

    let response =
        auth(session_client().delete(format!("{}/v1/files?path=scratch", harness.base_url)))
            .send()
            .await
            .expect("send");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.path_invalid");
}

#[tokio::test]
async fn delete_missing_returns_not_found() {
    let harness = Harness::spawn().await;
    let response =
        auth(session_client().delete(format!("{}/v1/files?path=absent", harness.base_url)))
            .send()
            .await
            .expect("send");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace.not_found");
}

async fn put_content(harness: &Harness, path: &str) -> reqwest::Response {
    auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": path,
            "encoding": "utf8",
            "content": "changed"
        }))
        .send()
        .await
        .expect("send")
}

async fn delete(harness: &Harness, path: &str) -> reqwest::Response {
    let url = reqwest::Url::parse_with_params(
        &format!("{}/v1/files", harness.base_url),
        &[("path", path)],
    )
    .expect("delete url");
    auth(session_client().delete(url))
        .send()
        .await
        .expect("send")
}

async fn assert_refused(response: reqwest::Response, code: &str, context: &str) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{context}");
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], code, "{context}");
}

#[cfg(unix)]
#[tokio::test]
async fn mutations_refuse_symlinks_that_escape_at_the_target_and_a_parent() {
    use std::os::unix::fs::symlink;

    let harness = Harness::spawn().await;
    let outside = tempfile::tempdir().expect("outside tempdir");
    let secret = outside.path().join("secret");
    std::fs::write(&secret, b"outside").expect("write outside");
    for base in [&harness.workspace_root, &harness.uploads_root] {
        symlink(&secret, base.join("link")).expect("target symlink");
        symlink(outside.path(), base.join("dir")).expect("parent symlink");
    }

    for path in ["link", "dir/secret", "dir/new"] {
        assert_refused(
            put_content(&harness, path).await,
            "workspace.symlink_escape",
            &format!("PUT {path}"),
        )
        .await;
    }
    for path in ["dir/secret", "dir/new"] {
        assert_refused(
            upload(&harness, path, b"changed").await,
            "workspace.symlink_escape",
            &format!("upload {path}"),
        )
        .await;
    }
    // An upload never writes through the entry at its name; the link's name is taken.
    assert_eq!(
        uploaded_path(upload(&harness, "link", b"changed").await).await,
        "link (2)"
    );
    for path in ["dir/secret", "uploads/dir/secret"] {
        assert_refused(
            delete(&harness, path).await,
            "workspace.symlink_escape",
            &format!("DELETE {path}"),
        )
        .await;
    }
    for path in ["link", "uploads/link"] {
        let response = delete(&harness, path).await;
        assert!(response.status().is_success(), "DELETE {path}");
    }

    assert_eq!(std::fs::read(&secret).expect("secret"), b"outside");
    assert!(!outside.path().join("new").exists());
    for base in [&harness.workspace_root, &harness.uploads_root] {
        assert!(std::fs::symlink_metadata(base.join("link")).is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn links_inside_the_root_read_write_and_delete_as_links() {
    use std::os::unix::fs::symlink;

    let harness = Harness::spawn().await;
    let root = &harness.workspace_root;
    std::fs::write(root.join("AGENTS.md"), b"rules").expect("target");
    symlink("AGENTS.md", root.join("CLAUDE.md")).expect("file link");
    std::fs::create_dir(root.join("real")).expect("real dir");
    symlink("real", root.join("linked")).expect("dir link");

    let read = auth(session_client().get(format!(
        "{}/v1/files/content?path=CLAUDE.md",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(read.status(), StatusCode::OK);
    let body: Value = read.json().await.expect("json");
    assert_eq!(body["data"]["content"], "rules");

    let written = put_content(&harness, "CLAUDE.md").await;
    assert_eq!(written.status(), StatusCode::OK);
    let body: Value = written.json().await.expect("json");
    assert_eq!(body["data"]["size"], 7);
    assert_eq!(
        std::fs::read(root.join("AGENTS.md")).expect("target"),
        b"changed"
    );
    assert!(
        std::fs::symlink_metadata(root.join("CLAUDE.md"))
            .expect("link kept")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        put_content(&harness, "linked/new.md").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        std::fs::read(root.join("real/new.md")).expect("through dir link"),
        b"changed"
    );

    assert!(delete(&harness, "CLAUDE.md").await.status().is_success());
    assert!(std::fs::symlink_metadata(root.join("CLAUDE.md")).is_err());
    assert!(root.join("AGENTS.md").is_file());
}

// ----- WebSocket -------------------------------------------------------------

async fn open_ws(
    base_url: &str,
    topics: &[&str],
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let ws_url = base_url.replacen("http://", "ws://", 1) + "/v1/ws";
    let mut request = ws_url.as_str().into_client_request().expect("ws request");
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {SESSION_KEY}").parse().expect("header"),
    );

    let (mut stream, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("ws connect");

    use futures::SinkExt;
    let subscribe = serde_json::json!({
        "type": "subscribe",
        "topics": topics
    });
    stream
        .send(tokio_tungstenite::tungstenite::Message::Text(
            subscribe.to_string().into(),
        ))
        .await
        .expect("subscribe");
    stream
}

async fn next_ws_event<S>(stream: &mut S) -> Value
where
    S: futures::Stream<
            Item = std::result::Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + Unpin,
{
    use futures::StreamExt;
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("ws timeout")
        .expect("ws closed")
        .expect("ws message");
    let text = match message {
        tokio_tungstenite::tungstenite::Message::Text(text) => text,
        other => panic!("expected text frame, got {other:?}"),
    };
    serde_json::from_str(text.as_str()).expect("ws json")
}

#[tokio::test]
async fn workspace_websocket_publishes_on_write() {
    let harness = Harness::spawn().await;
    let mut stream = open_ws(&harness.base_url, &["workspace"]).await;

    // Subscribe is async: let the server record the topic before the producer fires.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let response = auth(session_client().put(format!("{}/v1/files/content", harness.base_url)))
        .json(&serde_json::json!({
            "path": "ws-test.txt",
            "encoding": "utf8",
            "content": "watching"
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), StatusCode::OK);

    let event = next_ws_event(&mut stream).await;
    assert_eq!(event["type"], "event");
    assert_eq!(event["topic"], "workspace");
    assert_eq!(event["payload"]["kind"], "workspace.write");
    assert_eq!(event["payload"]["data"]["path"], "ws-test.txt");
    assert_eq!(event["payload"]["data"]["size"], 8);
}

#[tokio::test]
async fn workspace_websocket_publishes_on_upload_and_delete() {
    let harness = Harness::spawn().await;
    let mut stream = open_ws(&harness.base_url, &["workspace"]).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    assert_eq!(
        uploaded_path(upload(&harness, "uploads/evt.bin", &[1, 2, 3]).await).await,
        "uploads/evt.bin"
    );

    let event = next_ws_event(&mut stream).await;
    assert_eq!(event["payload"]["kind"], "workspace.upload");
    assert_eq!(event["payload"]["data"]["path"], "uploads/evt.bin");
    assert_eq!(event["payload"]["data"]["size"], 3);

    let delete = auth(session_client().delete(format!(
        "{}/v1/files?path=uploads/evt.bin",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(delete.status(), StatusCode::OK);

    let event = next_ws_event(&mut stream).await;
    assert_eq!(event["payload"]["kind"], "workspace.delete");
    assert_eq!(event["payload"]["data"]["path"], "uploads/evt.bin");
}

#[tokio::test]
async fn workspace_websocket_does_not_publish_on_read() {
    let harness = Harness::spawn().await;
    std::fs::write(harness.workspace_root.join("seen.txt"), b"hi").expect("write");
    let mut stream = open_ws(&harness.base_url, &["workspace"]).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let response = auth(session_client().get(format!(
        "{}/v1/files/content?path=seen.txt",
        harness.base_url
    )))
    .send()
    .await
    .expect("send");
    assert_eq!(response.status(), StatusCode::OK);

    use futures::StreamExt;
    let result = tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await;
    assert!(
        result.is_err(),
        "read should not publish; got event: {result:?}"
    );
}
