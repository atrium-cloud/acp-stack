//! Prompt/session input parsing and path resolution helpers.

use super::*;
use agent_client_protocol::v1::schema::Usage;

pub(super) enum Outcome {
    Settled(Result<Box<PromptResponse>>),
    Cancelled,
}

impl Outcome {
    /// Whether this outcome may replace a `stalled` row. A settled ACP call is
    /// the agent's own verdict on the turn; `Cancelled` is the token acps fires
    /// itself on agent stop, which says nothing about how the turn went.
    pub(super) fn replaces_stall(&self) -> bool {
        matches!(self, Outcome::Settled(_))
    }
}

/// Owned fields the spawned prompt task hands to the state store on settle.
/// Built before the settle write job so the writer thread never constructs
/// JSON payloads.
pub(super) struct TerminalOutcome {
    pub(super) status: PromptStatus,
    pub(super) stop_reason: Option<String>,
    pub(super) error_code: Option<String>,
    pub(super) error_message: Option<String>,
    pub(super) failure_class: Option<&'static str>,
    pub(super) failure_detail_json: Option<String>,
    pub(super) session_event: Option<TerminalSessionEvent>,
}

impl TerminalOutcome {
    pub(super) fn settlement(&self) -> PromptSettlement<'_> {
        PromptSettlement {
            status: self.status,
            stop_reason: self.stop_reason.as_deref(),
            error_code: self.error_code.as_deref(),
            error_message: self.error_message.as_deref(),
            failure_class: self.failure_class,
            failure_detail_json: self.failure_detail_json.as_deref(),
        }
    }

    /// The event announcing that this outcome replaced the sweeper's `stalled`
    /// verdict, so a reader that saw `prompt.stalled` learns how the turn ended.
    pub(super) fn stall_resolved_event(&self, prompt_id: &str) -> TerminalSessionEvent {
        TerminalSessionEvent {
            level: "info",
            source: EVENT_SOURCE_SYSTEM,
            kind: EVENT_KIND_PROMPT_STALL_RESOLVED,
            message: "prompt stall resolved",
            payload_json: self.outcome_payload(prompt_id),
        }
    }

    /// The event closing the turn, written after every other event its settle writes.
    pub(super) fn settled_event(&self, prompt_id: &str) -> TerminalSessionEvent {
        TerminalSessionEvent {
            level: "info",
            source: EVENT_SOURCE_SYSTEM,
            kind: EVENT_KIND_PROMPT_SETTLED,
            message: PROMPT_SETTLED_EVENT_MESSAGE,
            payload_json: self.outcome_payload(prompt_id),
        }
    }

    fn outcome_payload(&self, prompt_id: &str) -> String {
        prompt_outcome_payload(
            prompt_id,
            self.status,
            self.stop_reason.as_deref(),
            self.error_code.as_deref(),
        )
    }
}

/// Companion session-scoped event emitted alongside the terminal status write.
pub(super) struct TerminalSessionEvent {
    pub(super) level: &'static str,
    /// `acp` for counts the agent reported: the session status view reads any
    /// other source as user activity.
    pub(super) source: &'static str,
    pub(super) kind: &'static str,
    pub(super) message: &'static str,
    pub(super) payload_json: String,
}

/// Build the persisted taxonomy and session event for a settled prompt task.
pub(super) fn build_terminal_outcome_with_prompt_id(
    outcome: Outcome,
    prompt_id_for_event: Option<&str>,
) -> TerminalOutcome {
    match outcome {
        Outcome::Settled(Ok(response)) => {
            let stop_reason = response.stop_reason;
            let stop_str = stop_reason_str(stop_reason);
            let status = if stop_reason == StopReason::Cancelled {
                PromptStatus::Cancelled
            } else {
                PromptStatus::Completed
            };
            TerminalOutcome {
                status,
                stop_reason: Some(stop_str),
                error_code: None,
                error_message: None,
                failure_class: None,
                failure_detail_json: None,
                session_event: response
                    .usage
                    .as_ref()
                    .map(|usage| usage_reported_event(usage, prompt_id_for_event)),
            }
        }
        Outcome::Settled(Err(err)) => {
            let code = err.error_code().to_owned();
            let public = err.public_message();
            match &err {
                StackError::InferenceRequestFailed {
                    status_code,
                    reason_category,
                    provider_code,
                } => {
                    let failure_class = if (400..500).contains(status_code) {
                        FailureClass::Inference4xx
                    } else {
                        FailureClass::Inference5xx
                    };
                    let mut detail = json!({
                        "status_code": status_code,
                        "reason_category": reason_category,
                    });
                    if let Some(provider_code) = provider_code {
                        detail["provider_code"] = json!(provider_code);
                    }
                    // `public` is the scrubbed message already stored on the
                    // prompt row, so a transcript reads the cause off the event
                    // without a second read and local paths, I/O text, and
                    // subprocess output stay out of it.
                    let mut payload = detail.clone();
                    payload["prompt_id"] = json!(prompt_id_for_event);
                    payload["cause"] = json!(&public);
                    TerminalOutcome {
                        status: PromptStatus::Errored,
                        stop_reason: None,
                        error_code: Some(code),
                        error_message: Some(public),
                        failure_class: Some(failure_class.as_str()),
                        failure_detail_json: Some(detail.to_string()),
                        session_event: Some(TerminalSessionEvent {
                            level: "warn",
                            source: EVENT_SOURCE_SYSTEM,
                            kind: EVENT_KIND_PROMPT_INFERENCE_FAILED,
                            message: "inference endpoint failure",
                            payload_json: payload.to_string(),
                        }),
                    }
                }
                err => {
                    let Some(failure_class) = failure_class_for_prompt_error(err) else {
                        // The taxonomy has deliberate gaps; still emit the
                        // generic errored event so observers see the transition.
                        let payload = json!({
                            "prompt_id": prompt_id_for_event,
                            "error_code": code,
                            "cause": &public,
                        })
                        .to_string();
                        return TerminalOutcome {
                            status: PromptStatus::Errored,
                            stop_reason: None,
                            error_code: Some(code),
                            error_message: Some(public),
                            failure_class: None,
                            failure_detail_json: None,
                            session_event: Some(TerminalSessionEvent {
                                level: "error",
                                source: EVENT_SOURCE_SYSTEM,
                                kind: EVENT_KIND_PROMPT_ERRORED,
                                message: "prompt failed",
                                payload_json: payload,
                            }),
                        };
                    };
                    let payload = json!({
                        "prompt_id": prompt_id_for_event,
                        "error_code": code,
                        "cause": &public,
                    })
                    .to_string();
                    TerminalOutcome {
                        status: PromptStatus::Errored,
                        stop_reason: None,
                        error_code: Some(code),
                        error_message: Some(public),
                        failure_class: Some(failure_class.as_str()),
                        failure_detail_json: None,
                        session_event: Some(TerminalSessionEvent {
                            level: "error",
                            source: EVENT_SOURCE_SYSTEM,
                            kind: EVENT_KIND_PROMPT_ERRORED,
                            message: "prompt failed",
                            payload_json: payload,
                        }),
                    }
                }
            }
        }
        Outcome::Cancelled => TerminalOutcome {
            status: PromptStatus::Cancelled,
            stop_reason: Some("cancelled".to_owned()),
            error_code: None,
            error_message: None,
            failure_class: None,
            failure_detail_json: None,
            session_event: None,
        },
    }
}

/// Flat snake_case scalars, the shape the external log mirror keeps; optional
/// counts stay absent when the agent omitted them.
fn usage_reported_event(usage: &Usage, prompt_id: Option<&str>) -> TerminalSessionEvent {
    let mut payload = json!({
        "prompt_id": prompt_id,
        "total_tokens": usage.total_tokens,
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
    });
    for (key, count) in [
        ("thought_tokens", usage.thought_tokens),
        ("cached_read_tokens", usage.cached_read_tokens),
        ("cached_write_tokens", usage.cached_write_tokens),
    ] {
        if let Some(count) = count {
            payload[key] = json!(count);
        }
    }
    TerminalSessionEvent {
        level: "info",
        source: EVENT_SOURCE_ACP,
        kind: EVENT_KIND_PROMPT_USAGE_REPORTED,
        message: "agent turn usage reported",
        payload_json: payload.to_string(),
    }
}

fn failure_class_for_prompt_error(err: &StackError) -> Option<FailureClass> {
    match err {
        StackError::AgentRequestFailed { .. } => Some(FailureClass::AgentRequest),
        StackError::State(_)
        | StackError::StateWriterStopped
        | StackError::StateAccessFailed { .. } => Some(FailureClass::Sqlite),
        StackError::AgentSpawnFailed { .. }
        | StackError::AgentAlreadyRunning
        | StackError::AgentNotRunning
        | StackError::AgentInitializeFailed { .. }
        | StackError::AgentNotInitialized
        | StackError::AgentUnsupportedCapability { .. }
        | StackError::AgentApiRequest { .. }
        | StackError::AgentApiStatus { .. }
        | StackError::AgentTestFailed { .. } => Some(FailureClass::AgentProcess),
        StackError::ServeIo { .. } | StackError::ServeBind { .. } => Some(FailureClass::Daemon),
        _ => None,
    }
}

fn stop_reason_str(reason: StopReason) -> String {
    match reason {
        StopReason::EndTurn => "end_turn".to_owned(),
        StopReason::MaxTokens => "max_tokens".to_owned(),
        StopReason::MaxTurnRequests => "max_turn_requests".to_owned(),
        StopReason::Refusal => "refusal".to_owned(),
        StopReason::Cancelled => "cancelled".to_owned(),
        // StopReason is #[non_exhaustive]; future SDK additions surface as
        // the wire string verbatim until a typed mapping is added.
        other => format!("{other:?}").to_lowercase(),
    }
}

/// Convert client-supplied prompt JSON (a bare string, or an array of ACP
/// content blocks) into the typed `ContentBlock` vec the ACP SDK requires.
pub fn parse_prompt_blocks(prompt: &Value) -> Result<Vec<ContentBlock>> {
    let blocks = match prompt {
        Value::String(text) => vec![ContentBlock::Text(
            agent_client_protocol::v1::schema::TextContent::new(text.clone()),
        )],
        Value::Array(items) => {
            if items.is_empty() {
                return Err(StackError::PromptBodyEmpty);
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let block: ContentBlock = serde_json::from_value(item.clone())
                    .map_err(|err| StackError::PromptBodyInvalid(err.to_string()))?;
                out.push(block);
            }
            out
        }
        Value::Null => return Err(StackError::PromptBodyEmpty),
        other => {
            return Err(StackError::PromptBodyInvalid(format!(
                "prompt must be a string or array, got {}",
                value_kind(other)
            )));
        }
    };
    Ok(blocks)
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Parse the optional `mcp_servers` field of a session create/load body into
/// the SDK's `Vec<McpServer>`.
pub fn parse_mcp_servers(value: Option<&Value>) -> Result<Vec<McpServer>> {
    let Some(value) = value else {
        return Ok(vec![]);
    };
    if value.is_null() {
        return Ok(vec![]);
    }
    serde_json::from_value(value.clone())
        .map_err(|err| StackError::PromptBodyInvalid(format!("mcp_servers invalid: {err}")))
}

/// Hash `[agent].command` and compare against `expected_sha256`. Path
/// resolution MUST mirror what `tokio::process::Command` does at spawn time,
/// or the hash covers a different file than the one that runs.
pub(super) fn verify_agent_binary_sha256(
    command: &str,
    expected: &str,
    home: &std::path::Path,
) -> Result<()> {
    let path =
        resolve_command_path(command, home).ok_or_else(|| StackError::AgentInitializeFailed {
            reason: format!("agent command `{command}` not found on PATH"),
        })?;
    let bytes = std::fs::read(&path).map_err(|source| StackError::AgentSpawnFailed { source })?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        return Err(StackError::AgentSha256Mismatch {
            expected: expected.to_owned(),
            actual,
        });
    }
    Ok(())
}

/// Resolve `[agent].env` names against the secret store.
pub fn resolve_agent_env(
    agent: &AgentConfig,
    secrets: &SecretStore,
) -> Result<HashMap<String, String>> {
    let mut env = HashMap::with_capacity(agent.env.len());
    for entry in &agent.env {
        let (var_name, value) = crate::config::resolve_env_entry("[agent].env", entry, secrets)?;
        env.insert(var_name, value);
    }
    Ok(env)
}

pub(crate) fn resolve_session_cwd(raw: Option<String>, workspace_root: &str) -> Result<String> {
    let candidate = raw.unwrap_or_else(|| workspace_root.to_owned());
    let root_path = PathBuf::from(workspace_root);
    let candidate_path = PathBuf::from(&candidate);
    let invalid = |reason| StackError::SessionCwdInvalid {
        reason,
        source: None,
    };
    if !candidate_path.is_absolute() {
        return Err(invalid("session cwd must be an absolute path"));
    }
    if candidate_path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(invalid("session cwd must not contain `..` segments"));
    }
    let canonical_root =
        root_path
            .canonicalize()
            .map_err(|source| StackError::SessionCwdInvalid {
                reason: "workspace.root must be an existing directory",
                source: Some(source),
            })?;
    let canonical_candidate =
        candidate_path
            .canonicalize()
            .map_err(|source| StackError::SessionCwdInvalid {
                reason: "session cwd must be an existing directory under workspace.root",
                source: Some(source),
            })?;
    if !canonical_candidate.is_dir() {
        return Err(invalid("session cwd must be an existing directory"));
    }
    if !canonical_candidate.starts_with(&canonical_root) {
        return Err(invalid("session cwd must be under workspace.root"));
    }
    Ok(canonical_candidate.to_string_lossy().into_owned())
}

pub(super) fn stored_or_workspace_cwd(stored: &str, workspace_root: &str) -> String {
    if stored.is_empty() {
        workspace_root.to_owned()
    } else {
        stored.to_owned()
    }
}

pub(super) fn reject_closed_session(session: &SessionRecord) -> Result<()> {
    if session.status == SESSION_STATUS_CLOSED {
        return Err(StackError::SessionClosed {
            id: session.id.clone(),
        });
    }
    Ok(())
}

pub(super) fn resolve_agent_cwd(agent: &AgentConfig, workspace_root: &str) -> PathBuf {
    agent
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(workspace_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_agent_env_supports_templated_entries() {
        let home = tempfile::tempdir().expect("tempdir");
        let mut secrets = crate::secrets::SecretStore::open_or_create(home.path()).expect("store");
        secrets
            .set_many([("PLAIN", "p1"), ("TOK", "t1")])
            .expect("set secrets");
        let agent = AgentConfig {
            id: "test".to_owned(),
            name: "Test".to_owned(),
            command: "test".to_owned(),
            args: Vec::new(),
            cwd: None,
            env: vec!["PLAIN".to_owned(), "AUTH=Bearer ${TOK}".to_owned()],
            expected_sha256: None,
            restart: "on-crash".to_owned(),
            mode: None,
            model: None,
            effort: None,
            config_options: Default::default(),
            harness_version: None,
            adapter: None,
            adapter_override: None,
            provider: None,
            providers: None,
            subagent: None,
            auto_update: None,
            install: None,
        };

        let env = resolve_agent_env(&agent, &secrets).expect("resolve");

        assert_eq!(env["PLAIN"], "p1");
        assert_eq!(env["AUTH"], "Bearer t1");
        assert!(!env.contains_key("TOK"));
    }
}
