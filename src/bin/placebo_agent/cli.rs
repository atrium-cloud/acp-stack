use super::*;

#[derive(Debug, Parser)]
#[command(
    name = "placebo-agent",
    version,
    about = "Deterministic ACP test fixture agent.",
    color = clap::ColorChoice::Never
)]
pub(crate) struct Cli {
    #[arg(long, global = true)]
    pub(crate) print_logs: bool,
    #[arg(long, global = true, value_enum)]
    pub(crate) log_level: Option<LogLevel>,
    #[arg(long, global = true)]
    pub(crate) pure: bool,
    #[arg(long, global = true, default_value_t = 0)]
    pub(crate) port: u16,
    #[arg(long, global = true, default_value = "127.0.0.1")]
    pub(crate) hostname: String,
    #[arg(long, global = true, default_value_t = false)]
    pub(crate) mdns: bool,
    #[arg(long, global = true, default_value = "opencode.local")]
    pub(crate) mdns_domain: String,
    #[arg(long, global = true)]
    pub(crate) cors: Vec<String>,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Start ACP (Agent Client Protocol) server.
    Acp(AcpArgs),
}

#[derive(Debug, Args, Clone)]
pub(crate) struct AcpArgs {
    /// Working directory.
    #[arg(long, default_value_os_t = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(DEFAULT_CWD)))]
    pub(crate) cwd: PathBuf,
    #[arg(long, default_value = DEFAULT_CWD)]
    pub(crate) listed_cwd: PathBuf,
    #[arg(long)]
    pub(crate) assert_env_absent: Vec<String>,
    #[arg(long)]
    pub(crate) assert_env_present: Vec<String>,
    #[arg(long, num_args = 2)]
    pub(crate) assert_env_not_equals: Vec<String>,
    #[arg(long, num_args = 2)]
    pub(crate) assert_env_equals: Vec<String>,
    #[arg(long, num_args = 2)]
    pub(crate) assert_env_prefix: Vec<String>,
    #[arg(long)]
    pub(crate) no_cap_load_session: bool,
    #[arg(long)]
    pub(crate) no_cap_list_session: bool,
    #[arg(long)]
    pub(crate) no_cap_resume_session: bool,
    #[arg(long)]
    pub(crate) no_cap_close_session: bool,
    #[arg(long)]
    pub(crate) no_cap_delete_session: bool,
    /// Advertise `session/delete` but fail the call. Separates "the agent
    /// cannot delete sessions" from "the delete was attempted and failed",
    /// which are distinct cleanup verdicts.
    #[arg(long)]
    pub(crate) fail_delete_session: bool,
    #[arg(long)]
    pub(crate) no_cap_fork_session: bool,
    /// Advertise `mcpCapabilities.http = true`. Without it the placebo
    /// advertises no MCP capability at all.
    #[arg(long)]
    pub(crate) cap_mcp_http: bool,
    /// Advertise `_meta.acpStack.launchEnv` and write each `_acpStack/launch_env`
    /// request's params to this file, the way an adapter that takes a new
    /// launch env without a restart behaves.
    #[arg(long)]
    pub(crate) launch_env_record: Option<PathBuf>,
    /// Advertise `_meta.acpStack.forkTrim`, the way an adapter that trims a forked
    /// session's context does.
    #[arg(long)]
    pub(crate) cap_fork_trim: bool,
    /// Advertise `_meta.acpStack.forkThroughCursor`, the way an adapter that keeps a head
    /// fork through a named cursor's turn does.
    #[arg(long)]
    pub(crate) cap_fork_through_cursor: bool,
    /// Require `_meta.jetbrains.air.fork` to name this id on `session/fork`,
    /// the way the vendor adapters read their fork point.
    #[arg(long)]
    pub(crate) expect_air_fork_message_id: Option<String>,
    /// Stamp this id as the `messageId` of every `agent_message_chunk`, so a
    /// test can drive the anchor acp-stack translates an AIR fork point from.
    #[arg(long)]
    pub(crate) agent_message_id: Option<String>,
    /// Announce a fork-capable session cursor at intake of every prompt but a session's
    /// first, when the client advertises `session.cursors`, the way the vendor adapters do.
    /// It is anchored after the previous turn's last message, stamped `--agent-message-id`.
    #[arg(long, requires = "agent_message_id")]
    pub(crate) announce_fork_cursors: bool,
    /// Announce those cursors after the turn's output, just before the prompt response,
    /// the way pi-acp does.
    #[arg(long)]
    pub(crate) fork_cursors_at_settle: bool,
    /// Skip the cursor for this 1-based prompt of each session, the way a slash command
    /// gets none.
    #[arg(long)]
    pub(crate) cursorless_prompt: Option<u64>,
    /// Return every prompt's cursor id, first prompt included, on its response as
    /// `_meta.acpStack.promptCursorId`, the way pi-acp does.
    #[arg(long)]
    pub(crate) response_cursor_ids: bool,
    /// Answer every `session/fork` that names a `cursorId` with `invalidParams`, the way an
    /// adapter that no longer holds the cursor does.
    #[arg(long)]
    pub(crate) reject_fork_cursors: bool,
    /// Answer every `session/fork` without config options, the way an adapter that
    /// advertises them only on `session/new` does.
    #[arg(long)]
    pub(crate) fork_omits_config_options: bool,
    /// Append the fork point keys of each `session/fork` request to this file as one JSON
    /// line, with its `_meta.acpStack` when it carries one.
    #[arg(long)]
    pub(crate) fork_record: Option<PathBuf>,
    /// Attach this ACP `Usage` JSON to every `PromptResponse`, the way an
    /// adapter that reports end-turn token usage settles its turns.
    #[arg(long, value_parser = parse_prompt_usage)]
    pub(crate) prompt_usage: Option<Usage>,
    /// Reject `session/prompt` with `invalidParams` for any session this process
    /// has not opened through `session/new`, `session/load`, `session/resume`, or
    /// `session/fork`, the way a restarted adapter rejects a session id it has
    /// never heard of.
    #[arg(long)]
    pub(crate) reject_unopened_session_prompt: bool,
    /// Reject `session/close` the same way for a session this process does not hold; a close
    /// releases the session it names.
    #[arg(long)]
    pub(crate) reject_unopened_session_close: bool,
    #[arg(long)]
    pub(crate) prompt_silent: bool,
    #[arg(long)]
    pub(crate) initialize_error: bool,
    #[arg(long)]
    pub(crate) require_client_info: bool,
    #[arg(long)]
    pub(crate) session_new_error: bool,
    #[arg(long)]
    pub(crate) session_new_stall: bool,
    /// Never answer `session/resume`, holding it off the dispatch loop so other
    /// requests are still served, and create this file once one is parked so a
    /// test can wait for the client to be mid-request.
    #[arg(long)]
    pub(crate) session_resume_stall_marker: Option<PathBuf>,
    /// Write this many numbered lines to stderr at startup.
    #[arg(long, default_value_t = 0)]
    pub(crate) stderr_lines: usize,
    /// Write this text as one stderr line at startup, after any `--stderr-lines`.
    #[arg(long)]
    pub(crate) stderr_echo: Option<String>,
    /// Exit the process on `session/new` without answering it.
    #[arg(long)]
    pub(crate) session_new_exit: bool,
    /// Fail `session/new` with this text in both the error message and its `data`.
    #[arg(long)]
    pub(crate) session_new_error_detail: Option<String>,
    #[arg(long)]
    pub(crate) prompt_error: bool,
    #[arg(long)]
    pub(crate) prompt_inference_error: Option<String>,
    #[arg(long)]
    pub(crate) prompt_inference_error_after_update: Option<String>,
    #[arg(long)]
    pub(crate) prompt_response_delay_ms: Option<u64>,
    #[arg(long)]
    pub(crate) prompt_stall_after_update: bool,
    /// Settle the turn as cancelled once a `session/cancel` issued after the turn
    /// started arrives, after this extra delay. The wait runs off the dispatch loop,
    /// so the notification is still processed while the turn is open.
    #[arg(long)]
    pub(crate) prompt_settle_cancel_after_ms: Option<u64>,
    /// Hold the turn open forever while still processing incoming messages:
    /// `session/cancel` is accepted and acknowledged, and the prompt response
    /// never comes.
    #[arg(long)]
    pub(crate) prompt_never_settle: bool,
    #[arg(long)]
    pub(crate) request_permission_then_cancel: bool,
    /// Hold the turn open on a `session/request_permission` the agent never
    /// cancels itself: the turn settles only once the client answers, mirroring
    /// an adapter parked on an operator decision. A `cancelled` outcome settles
    /// the turn as cancelled; a selected option ends it as a normal turn.
    #[arg(long)]
    pub(crate) prompt_await_permission: bool,
    /// How many permission requests the turn raises in sequence, each one only
    /// after the previous is answered. Rounds past the first land after a
    /// `session/cancel` has already gone out, exercising a client that keeps
    /// answering for as long as the turn is open.
    #[arg(long, default_value_t = 1)]
    pub(crate) prompt_await_permission_rounds: u32,
    /// Delegate each turn to a subagent: announce `<session>:subagent` on the prompted
    /// session with a cancel grant, stream one chunk on it, and report it idle before the
    /// turn ends.
    #[arg(long)]
    pub(crate) announce_subagent: bool,
    /// With `--announce-subagent`, the subagent raises a `session/request_permission` and
    /// the turn waits for the answer. A `session/cancel` of the parent meanwhile cancels the
    /// subagent's work: it reports `idle` with `stopReason: "cancelled"` and leaves its
    /// request open for the client to settle.
    #[arg(long)]
    pub(crate) subagent_permission: bool,
    /// With `--announce-subagent`, the subagent delegates to a subagent of its own.
    #[arg(long)]
    pub(crate) subagent_nested: bool,
    /// With `--announce-subagent`, the subagent reports a three-step plan the way pi-acp does,
    /// one stage per root prompt: the first step in progress, then two done and the last in
    /// progress, then an empty plan.
    #[arg(long, requires = "announce_subagent")]
    pub(crate) subagent_plan: bool,
    /// On `session/load`, replay a subagent of the loaded session as running with a
    /// cancel grant before answering, then report it idle with no capabilities after
    /// the answer, the way an adapter separates history from current state.
    #[arg(long)]
    pub(crate) subagent_load_replay: bool,
    /// On `session/resume`, report a subagent of the resumed session as running with a
    /// cancel grant before answering, the way an adapter reports current state without
    /// replay.
    #[arg(long)]
    pub(crate) subagent_resume_grant: bool,
    /// Run one shell call per turn and move its process to the background, the way pi-acp
    /// does: a `tool_call` with `_meta.terminal_info`, then an update `completed` with
    /// `_meta.acpStack.backgrounded`. The process keeps running past the turn.
    #[arg(long)]
    pub(crate) background_terminal: bool,
    /// With `--background-terminal`, report the process's exit this long after the turn
    /// ends, as an update carrying only `_meta.terminal_exit` with exit code 0.
    #[arg(long, requires = "background_terminal")]
    pub(crate) background_terminal_exit_after_ms: Option<u64>,
    /// After each turn settles, start a turn of the agent's own the way pi-acp does: a
    /// `session_info_update` with `_meta.acpStack.agentTurn` `running`, one chunk, and after
    /// this long one with `ended`.
    #[arg(long)]
    pub(crate) agent_turn_hold_ms: Option<u64>,
    /// Before answering `session/close`, send this many message chunks, then
    /// `--background-terminal`'s shell call and an agent-started turn left running: work the
    /// agent reported right before the close, queued behind a backlog of updates.
    #[arg(long)]
    pub(crate) close_session_backlog: Option<usize>,
    /// Run one `execute` tool call that stays silent for this long: announce it
    /// `in_progress`, send nothing until the hold ends, then complete it and end
    /// the turn, the way an adapter reports a long shell command.
    #[arg(long)]
    pub(crate) prompt_tool_call_hold_ms: Option<u64>,
    /// Announce an `in_progress` tool call, then exit the process mid-turn,
    /// leaving the tool call open and the prompt unanswered.
    #[arg(long)]
    pub(crate) prompt_tool_call_then_exit: bool,
    #[arg(long)]
    pub(crate) session_list_paginated: bool,
    #[arg(long)]
    pub(crate) session_list_repeated_cursor: bool,
    #[arg(long)]
    pub(crate) model_config_option: Option<String>,
    #[arg(long, default_value = "model")]
    pub(crate) model_config_option_id: String,
    /// Extra select config option: `<id>[@<category>]=<current>:<v1>,<v2>,...`.
    /// Repeatable. An empty category segment advertises a category-less option.
    #[arg(long)]
    pub(crate) config_option_select: Vec<String>,
    /// Extra boolean config option: `<id>[@<category>]=<true|false>`. Repeatable.
    #[arg(long)]
    pub(crate) config_option_boolean: Vec<String>,
    /// Model-dependent select config option:
    /// `<model-value>=<id>[@<category>]=<current>:<v1>,<v2>,...`. Repeatable. Replaces the
    /// `--config-option-select` entry with the same id while `<model-value>` is the applied
    /// model, mirroring adapters that advertise per-model reasoning-effort lists.
    #[arg(long)]
    pub(crate) config_option_select_for_model: Vec<String>,
    /// Advertise native session modes on `session/new`: repeatable mode id. When
    /// any is given, the response carries a `modes` (SessionModeState) instead of
    /// a mode config option, exercising the native `session/set_mode` lane.
    #[arg(long)]
    pub(crate) session_mode: Vec<String>,
    /// Current native mode id (defaults to the first `--session-mode`).
    #[arg(long)]
    pub(crate) session_mode_current: Option<String>,
    /// Fail `session/prompt` unless this mode id was applied via `session/set_mode`
    /// first, proving the native mode lane fired.
    #[arg(long)]
    pub(crate) expect_mode: Option<String>,
    /// Write the testflight artifact only when the session's effective native mode
    /// is one of these ids; otherwise end the turn without writing, mirroring a
    /// plan-style mode that blocks writes. Empty means always write. Repeatable.
    #[arg(long)]
    pub(crate) testflight_write_modes: Vec<String>,
    /// After each `session/set_config_option`, also emit a
    /// `config_option_update` session notification carrying the full list.
    #[arg(long)]
    pub(crate) emit_config_option_update: bool,
    /// Right after answering `session/new`, `session/fork`, or
    /// `session/set_config_option`, send an `agent_message_chunk` on that session
    /// reading `after-answer:<method>`, the way an adapter streams its first
    /// updates as a session opens.
    #[arg(long)]
    pub(crate) emit_update_after_answer: bool,
    /// Answer every `session/set_config_option` with a JSON-RPC error.
    #[arg(long)]
    pub(crate) fail_set_config_option: bool,
    /// Answer every `session/set_mode` with a JSON-RPC error.
    #[arg(long)]
    pub(crate) fail_set_mode: bool,
    /// Answer `session/set_config_option` without the model-category option, the way adapters
    /// that return only the options affected by the change do.
    #[arg(long)]
    pub(crate) set_config_option_omits_model: bool,
    /// Strict-agent mode: `session/set_config_option` responds with an empty
    /// list, so the notification (see `--emit-config-option-update`) is the
    /// only carrier of the refreshed state.
    #[arg(long)]
    pub(crate) set_config_option_responds_empty: bool,
    /// Strict-agent mode: return session config options only when the client
    /// advertised `session.configOptions` support at initialize.
    #[arg(long)]
    pub(crate) require_client_config_options: bool,
    /// Strict-agent mode: drive `terminal/*` only when the client advertised
    /// `terminal: true` at initialize.
    #[arg(long)]
    pub(crate) require_terminal: bool,
    /// During prompt handling, run this program through a client terminal and
    /// report the round-trip as a `terminal-report:` message chunk.
    #[arg(long)]
    pub(crate) terminal_command: Option<String>,
    #[arg(long)]
    pub(crate) terminal_arg: Vec<String>,
    #[arg(long)]
    pub(crate) terminal_byte_limit: Option<u64>,
    #[arg(long)]
    pub(crate) terminal_cwd: Option<PathBuf>,
    /// Kill the terminal right after creation instead of waiting for natural
    /// exit.
    #[arg(long)]
    pub(crate) terminal_kill: bool,
    /// Cancel the first wait request, verify the terminal remains usable,
    /// then kill and complete the normal wait/release lifecycle.
    #[arg(long)]
    pub(crate) terminal_cancel_wait: bool,
    /// Create the terminal and leave it running: no wait, kill, or release.
    /// Exercises the client's shutdown kill-and-release path.
    #[arg(long)]
    pub(crate) terminal_orphan: bool,
    /// Call `terminal/release` with an unknown id and report the error code.
    #[arg(long)]
    pub(crate) terminal_release_unknown: bool,
    /// Strict-agent mode: drive `fs/*` only when the client advertised both
    /// `fs.readTextFile` and `fs.writeTextFile` at initialize.
    #[arg(long)]
    pub(crate) require_fs: bool,
    /// During prompt handling, write this file via `fs/write_text_file` and
    /// report the round-trip.
    #[arg(long)]
    pub(crate) fs_write_path: Option<PathBuf>,
    #[arg(long, default_value = "fs-probe-content")]
    pub(crate) fs_write_content: String,
    /// During prompt handling, read this file via `fs/read_text_file`.
    #[arg(long)]
    pub(crate) fs_read_path: Option<PathBuf>,
    #[arg(long)]
    pub(crate) fs_read_line: Option<u32>,
    #[arg(long)]
    pub(crate) fs_read_limit: Option<u32>,
    /// Fail `session/prompt` unless `<id>=<value>` was applied via
    /// `session/set_config_option` on this session first, proving the config lane
    /// fired. Repeatable.
    #[arg(long)]
    pub(crate) expect_config_option: Vec<String>,
    #[arg(long)]
    pub(crate) write_pid: Option<PathBuf>,
}

fn parse_prompt_usage(raw: &str) -> Result<Usage, String> {
    serde_json::from_str(raw).map_err(|err| format!("invalid ACP Usage JSON: {err}"))
}
