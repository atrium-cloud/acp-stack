//! Background-task changes read off live shell tool calls: a `tool_call` with a terminal names
//! the command, `_meta.acpStack.backgrounded` on the update that ends it starts the task, and a
//! later update carrying only `_meta.terminal_exit` reports the process's exit.

use agent_client_protocol::v1::schema::ToolCallStatus;

use super::*;
use crate::state::BackgroundTaskChange;

const ACP_STACK_META_KEY: &str = "acpStack";
const BACKGROUNDED_META_KEY: &str = "backgrounded";
const TERMINAL_INFO_META_KEY: &str = "terminal_info";
const TERMINAL_EXIT_META_KEY: &str = "terminal_exit";
const TERMINAL_CWD_KEY: &str = "cwd";
const TERMINAL_EXIT_CODE_KEY: &str = "exit_code";

/// Most shell calls one sink tracks open at once; a call past it backgrounds without a title.
const MAX_OPEN_SHELL_CALLS: usize = 1024;

/// A shell call between its `tool_call` and the update that ends it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenShellCall {
    title: String,
    cwd: Option<String>,
}

/// The open shell calls of one agent connection, keyed by agent session id and tool call id.
#[derive(Debug, Default)]
pub(super) struct OpenShellCalls {
    calls: HashMap<(String, String), OpenShellCall>,
}

impl OpenShellCalls {
    /// Track `update` and return the background-task change it carries.
    pub(super) fn background_task_change(
        &mut self,
        agent_session_id: &str,
        update: &SessionUpdate,
    ) -> Option<BackgroundTaskChange> {
        match update {
            SessionUpdate::ToolCall(call) => {
                let terminal = call.meta.as_ref()?.get(TERMINAL_INFO_META_KEY)?;
                if self.calls.len() >= MAX_OPEN_SHELL_CALLS {
                    tracing::warn!(
                        agent_session_id,
                        tool_call_id = %call.tool_call_id.0,
                        open = self.calls.len(),
                        "too many open ACP shell calls; this one backgrounds without a title"
                    );
                    return None;
                }
                self.calls.insert(
                    (agent_session_id.to_owned(), call.tool_call_id.0.to_string()),
                    OpenShellCall {
                        title: call.title.clone(),
                        cwd: terminal
                            .get(TERMINAL_CWD_KEY)
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                    },
                );
                None
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let tool_call_id = update.tool_call_id.0.to_string();
                let meta = update.meta.as_ref();
                let backgrounded = meta
                    .and_then(|meta| meta.get(ACP_STACK_META_KEY))
                    .and_then(|acp_stack| acp_stack.get(BACKGROUNDED_META_KEY))
                    .and_then(serde_json::Value::as_bool)
                    == Some(true);
                let key = (agent_session_id.to_owned(), tool_call_id);
                if backgrounded {
                    let call = self.calls.remove(&key);
                    return Some(BackgroundTaskChange::Started {
                        title: update
                            .fields
                            .title
                            .clone()
                            .or_else(|| call.as_ref().map(|call| call.title.clone())),
                        cwd: call.and_then(|call| call.cwd),
                        tool_call_id: key.1,
                    });
                }
                if let Some(status) = &update.fields.status {
                    if matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
                        self.calls.remove(&key);
                    }
                    return None;
                }
                let exit = meta?.get(TERMINAL_EXIT_META_KEY)?;
                Some(BackgroundTaskChange::Exited {
                    exit_code: exit
                        .get(TERMINAL_EXIT_CODE_KEY)
                        .and_then(serde_json::Value::as_i64),
                    tool_call_id: key.1,
                })
            }
            _ => None,
        }
    }

    pub(super) fn forget_session(&mut self, agent_session_id: &str) {
        self.calls
            .retain(|(session_id, _), _| session_id != agent_session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_lone_terminal_exit_reports_a_background_exit() {
        let mut calls = OpenShellCalls::default();
        let exit = r#"{"terminal_id":"call_1","exit_code":null,"signal":null}"#;
        for (update, change) in [
            (
                r#"{"sessionUpdate":"tool_call","toolCallId":"call_1","title":"ls","_meta":{"terminal_info":{"terminal_id":"call_1"}}}"#.to_owned(),
                None,
            ),
            (
                format!(r#"{{"sessionUpdate":"tool_call_update","toolCallId":"call_1","status":"completed","_meta":{{"terminal_exit":{exit}}}}}"#),
                None,
            ),
            (
                format!(r#"{{"sessionUpdate":"tool_call_update","toolCallId":"call_1","_meta":{{"terminal_exit":{exit}}}}}"#),
                Some(BackgroundTaskChange::Exited {
                    tool_call_id: "call_1".to_owned(),
                    exit_code: None,
                }),
            ),
        ] {
            let update = serde_json::from_str(&update).expect("session update");
            assert_eq!(calls.background_task_change("sess", &update), change);
        }
        assert!(calls.calls.is_empty());
    }
}
