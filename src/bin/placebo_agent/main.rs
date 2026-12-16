use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, ClientCapabilities, CloseSessionRequest,
    CloseSessionResponse, ConfigOptionUpdate, ContentBlock, ContentChunk, CreateTerminalRequest,
    CursorAnchor, CursorAnchorPosition, CursorCapabilities, CursorForkCapabilities,
    CursorMessageAnchor, CursorUpdate, DeleteSessionRequest, DeleteSessionResponse,
    ForkSessionRequest, ForkSessionResponse, IdleStateUpdate, IdleStopReason, Implementation,
    InitializeRequest, InitializeResponse, KillTerminalRequest, ListSessionsRequest,
    ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, McpCapabilities, MessageId,
    NewSessionRequest, NewSessionResponse, PromptCapabilities, PromptRequest, PromptResponse,
    ReadTextFileRequest, ReleaseTerminalRequest, RequestPermissionOutcome,
    RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse, RunningStateUpdate,
    SessionCancelCapabilities, SessionCapabilities, SessionCloseCapabilities, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOption,
    SessionDeleteCapabilities, SessionForkCapabilities, SessionId, SessionInfo,
    SessionListCapabilities, SessionMode, SessionModeState, SessionNotification,
    SessionResumeCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, StateUpdate,
    StopReason, SubagentSessionCapabilities, SubagentUpdate, TerminalId, TerminalOutputRequest,
    TextContent, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, Usage,
    WaitForTerminalExitRequest, WriteTextFileRequest,
};
use agent_client_protocol::v1::schema::{PermissionOption, PermissionOptionKind};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client, Error};
use clap::{Args, Parser, Subcommand, ValueEnum};
use tokio::sync::Mutex;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

mod cli;
mod probes;
mod prompt;
mod sessions;
mod state;

use cli::*;
use probes::*;
use prompt::*;
use sessions::*;
use state::*;

const FIXTURE_SESSION_PREFIX: &str = "sess_fake_";
const LISTED_SESSION_ID: &str = "sess_listed_0";
const LISTED_PAGE_1_SESSION_ID: &str = "sess_listed_page_1";
const LISTED_PAGE_2_SESSION_ID: &str = "sess_listed_page_2";
const LIST_PAGE_2_CURSOR: &str = "page-2";
const REPEATED_CURSOR: &str = "repeat";
const FIXTURE_ORIGIN: &str = "placebo-agent";
const TESTFLIGHT_MARKER: &str = ".acp-stack-testflight.txt";
const TESTFLIGHT_CONTENT: &[u8] = b"acp-stack testflight ok\n";
const FIRST_CHUNK: &str = "chunk-1";
const SECOND_CHUNK: &str = "chunk-2";
/// `cursorId` of the fork cursor announced for a session's Nth prompt is this plus N.
const FORK_CURSOR_PREFIX: &str = "cursor_prompt_";
/// Text of the `--emit-update-after-answer` chunk, followed by the answered method.
const AFTER_ANSWER_CHUNK_PREFIX: &str = "after-answer:";
const DEFAULT_CWD: &str = "/tmp";
const LISTED_UPDATED_AT: &str = "2026-05-25T00:00:00Z";
const LISTED_PAGE_2_UPDATED_AT: &str = "2026-05-25T00:00:01Z";
const CREATED_UPDATED_AT: &str = "2026-05-25T00:00:02Z";
const STALL_SLEEP: Duration = Duration::from_secs(3600);
/// Cadence for the off-loop wait on a `session/cancel` notification, which
/// `handle_cancel` records under the same lock this poll reads.
const CANCEL_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);
const TOOL_CALL_ID: &str = "tool_placebo_execute";
const TOOL_CALL_TITLE: &str = "placebo shell command";
/// Long enough for the transport to deliver the `tool_call` notification
/// before `--prompt-tool-call-then-exit` takes the process down.
const TOOL_CALL_EXIT_DELAY: Duration = Duration::from_millis(200);
const TOOL_CALL_EXIT_STATUS: i32 = 1;
/// A subagent's id is its parent's id with this suffix, the shape codex-acp uses.
const SUBAGENT_SESSION_SUFFIX: &str = ":subagent";
const SUBAGENT_TITLE: &str = "placebo subagent";
const SUBAGENT_CHUNK: &str = "subagent-chunk";
const SUBAGENT_TOOL_CALL_ID: &str = "tool_subagent_permission";
/// `--subagent-plan`'s entry statuses at the root's first, second, and later prompts.
const SUBAGENT_PLAN_STAGES: [&[&str]; 3] = [
    &["in_progress", "pending", "pending"],
    &["completed", "completed", "in_progress"],
    &[],
];
/// The `priority` pi-acp gives every plan entry.
const SUBAGENT_PLAN_PRIORITY: &str = "medium";
/// The `--background-terminal` shell call: its id, also its terminal id, and its command.
const BACKGROUND_TOOL_CALL_ID: &str = "tool_placebo_background";
const BACKGROUND_COMMAND: &str = "placebo dev server";
/// Text of the chunk an `--agent-turn-hold-ms` turn streams.
const AGENT_TURN_CHUNK: &str = "agent-turn-chunk";

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Acp(args) => run_acp(args).await,
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

async fn run_acp(args: AcpArgs) -> agent_client_protocol::Result<()> {
    if let Some(path) = &args.write_pid {
        tokio::fs::write(path, std::process::id().to_string())
            .await
            .map_err(Error::into_internal_error)?;
    }
    for index in 0..args.stderr_lines {
        eprintln!("placebo stderr line {index}");
    }
    if let Some(text) = &args.stderr_echo {
        eprintln!("{text}");
    }

    let state = Arc::new(Mutex::new(PlaceboState::new(args)));
    Agent
        .v1()
        .name("placebo-agent")
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_initialize(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_new_session(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_list_sessions(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_set_config_option(Arc::clone(&state), request, responder, connection)
                        .await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_set_mode(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_load_session(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_resume_session(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_close_session(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_delete_session(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_fork_session(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_prompt(Arc::clone(&state), request, responder, connection).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        // Untyped requests match every method, so this stays behind every typed handler.
        .on_receive_request(
            {
                let state = Arc::clone(&state);
                async move |request, responder, connection| {
                    handle_extension_request(Arc::clone(&state), request, responder, connection)
                        .await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let state = Arc::clone(&state);
                async move |notification, connection| {
                    handle_cancel(Arc::clone(&state), notification, connection).await
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(agent_client_protocol::ByteStreams::new(
            tokio::io::stdout().compat_write(),
            tokio::io::stdin().compat(),
        ))
        .await
}
