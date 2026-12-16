# ACP Bridge

`acp-stack` is an ACP client. The configured agent is the ACP server process, launched over stdio unless an adapter provides that stdio surface.

## Initialization

When the agent starts, the bridge initializes ACP v1 with `clientInfo.name = "acp-stack"` and the running package version, then records the advertised capabilities. The agent must return protocol version 1; any other version closes the provisional connection before the agent becomes ready. Capability snapshots are exposed through the API and decide which session operations are available.

The advertisement is also captured session-free. The init capability probe spawns the agent, completes only the `initialize` handshake, persists the capability snapshot to state, and terminates the process.

### Reported capability snapshot

The snapshot persisted at agent start, restart, and switch, and after init, is the effective capability set: what acp-stack can actually drive for this agent, which is the handshake advertisement plus what the agent catalog declares. A consumer reading the snapshot needs no second input to decide which session operations are available. It is served by `GET /v1/agent/capabilities` and stored in `agent_capabilities`.

The `capabilities` map is the agent's own advertisement, unchanged, and the snapshot carries the adapter's catalog-declared `fork_point` dialect and `fork_keeps_cursors` declaration beside it. An agent that advertises `sessionCapabilities.fork` can be forked at a prompt; whether a given prompt can be named is that prompt's `message_id_acknowledged` (see [Fork Points](#fork-points)).

Initialization failure prevents the agent from becoming ready and is reported in agent status.

For Kimi Code, the bridge derives Kimi's process-only model API key, selected model, and lane endpoint from the active lane's encrypted key ref. The derivation happens before launching `kimi acp`.

The lane endpoint is the provider row's Kimi base from `data/providers.toml` (paired with the row's `provider_type` wire) or a custom provider's base URL. A legacy config that omits `[agent.provider]` uses the mainland subscription endpoint. Canonical config keeps only the encrypted key ref; the derived values live in the launched process alone.

For Pi Agent, the bridge sets the process-only `PI_ACP_PI_BIN` to the managed `pi` path before launching `pi-acp`. The adapter bundle carries no Pi, so this names the harness it drives. For active provider rows with several endpoints, the bridge also sets `PI_ACP_HIDE_PROVIDERS` to the Pi providers of the endpoints each row's key cannot use, read from the endpoint probe's cached verdicts, and `PI_ACP_PROVIDER_MODELS` to the model ids each endpoint's keyed listing returned (see [Pi Agent launch](../../agents/pi.md#launch)). Declaring any of these variables in `[agent].env` is rejected.

### Launch Env (local extension)

An adapter that launches its agent per session can take a new provider env without a restart. It advertises `agentCapabilities._meta.acpStack.launchEnv` as an object at `initialize`.

After a `provider-credential-set` apply whose providers differ from the ones the running adapter holds, the apply probes the endpoints, then the bridge sends the request below; once the adapter answers, the native config is rewritten from the same verdicts, as at a launch. Each request is the whole state: `env` holds every resolved provider variable to set, except one the network provider's `workload_env` overrides at spawn; `unset` every provider-owned variable name the set leaves out and no other spawn source sets (a `secret-environment` namespace, `[workspace.sandbox].workload_env`, the network provider's `workload_env`), which the adapter removes from its inherited env; and `hideProviders` the full hide list as `PI_ACP_HIDE_PROVIDERS` carries it. For Pi, `env` also carries `PI_ACP_PROVIDER_MODELS` while an endpoint lists models, and `unset` names it otherwise.

```json
{ "jsonrpc": "2.0", "id": 7, "method": "_acpStack/launch_env", "params": { "env": { "OPENROUTER_API_KEY": "sk-or-..." }, "unset": ["OPENAI_API_KEY"], "hideProviders": [] } }
```

- The adapter answers `{}` and applies the env to every agent launch after it.
- On success the apply answers `agent_environment: "live"`, the status route's loaded providers become the applied set, and an `on-crash` respawn launches with this env and the Agent config it was resolved from, so the respawn's `PI_ACP_HIDE_PROVIDERS` covers the pushed set. A replay of the same set finds them matching and sends nothing.
- An adapter without the capability, a custom provider in the default or subagent slot (its key is not a provider variable the request carries), a failed request, a native config rewrite that fails after it, or no answer within 10 seconds answers `restart_required`. The failure is logged with the adapter's error redacted and bounded.
- An agent start needs no request: the process env is fresh.
- The launch-env overlay `PUT /v1/agent/launch-env` stores is layered into every spawn's env and rides every request: `env` also carries each overlay variable, and `unset` each name the running adapter was spawned with that the overlay has since dropped. A change to the overlay sends the same whole request to a running adapter.
- The params carry key values. The request's `Debug` prints names only, and no log line, trace frame or event records them.

### Fork Instructions (local extension)

An adapter that takes instructions for a forked session advertises `agentCapabilities._meta.acpStack.forkInstructions` as an object at `initialize`.

- A `POST /v1/sessions/{id}/fork` carrying `instructions` sends them on `session/fork` as `_meta.acpStack.forkInstructions`, a string, beside any `_meta.jetbrains.air.fork` point and any `cursorId`. The cursor's retry at the dialect's point carries them too.
- The adapter decides how its agent receives them. The text lives only in that request: the child's prompt rows, events, and logs hold what the fork holds.
- An adapter without the capability is forked without them, and the child records `session.fork.instructions_skipped`.

### Fork Trim (local extension)

An adapter that trims a forked session's context advertises `agentCapabilities._meta.acpStack.forkTrim` as an object at `initialize`.

- A `POST /v1/sessions/{id}/fork` carrying `trim: true` sends `_meta.acpStack.forkTrim: true` on `session/fork`, beside any `forkInstructions`, `_meta.jetbrains.air.fork` point and `cursorId`. The cursor's retry at the dialect's point carries it too.
- The adapter decides what it trims from the context its agent receives. The child's prompt rows and events hold the whole conversation the fork holds.
- An adapter without the capability is forked untrimmed, and the child records `session.fork.trim_skipped`.

### Fork Through Cursor (local extension)

An adapter that keeps a head fork through a named turn advertises `agentCapabilities._meta.acpStack.forkThroughCursor` as an object at `initialize`.

- A head fork (a `POST /v1/sessions/{id}/fork` without `message_id`) sends `_meta.acpStack.forkThroughCursorId` on `session/fork`, beside any `forkInstructions` and `forkTrim`. Its value is the cursor recorded for the newest prompt the fork holds, the same id a breakpoint fork at that prompt sends as `cursorId`.
- `cursorId` cuts before its prompt. `forkThroughCursorId` keeps its prompt and that prompt's turn, and cuts after them.
- An adapter that rejects the cursor fails the fork with its error. acp-stack sends no retry without the field, which would bring back the cut mismatch the field closes.
- A breakpoint fork never carries it. A head fork whose newest held prompt has no recorded cursor, or an adapter without the capability, sends the request without it, and the adapter cuts at its own settled head.

### Client capabilities

The initialize request advertises the client capabilities `acp-stack` implements. Each flag is advertised only when its agent-to-client handlers exist, so the wire contract claims only support the runtime serves.

| Capability              | Advertised | Notes                                                                                                   |
| ----------------------- | ---------- | ------------------------------------------------------------------------------------------------------- |
| `fs.readTextFile`       | yes        | Workspace-contained disk read with optional 1-based `line`/`limit`                                      |
| `fs.writeTextFile`      | yes        | Workspace-contained atomic write-through plus a durable `fs.write` audit event                          |
| `terminal`              | yes        | All five `terminal/*` methods, backed by the terminal registry below                                    |
| `session.configOptions` | yes        | Without the `boolean` sub-capability: `session/set_config_option` currently sends value-id options only |
| `subagents`             | yes        | Unstable: agent-created child sessions, see [Subagent Sessions](#subagent-sessions)                      |
| `auth.terminal`         | no         | Interactive login flows are excluded by the headless scope                                              |
| `elicitation`           | no         | Interactive user prompts are excluded by the headless scope                                             |
| `mcp/*` over ACP        | no         | Unstable upstream                                                                                       |

## Client terminals

`terminal/create` executes directly, because there is no permission-service gate on terminal spawns. The VM is the security boundary; agents send `session/request_permission` separately when their own policy requires review. Every created terminal is recorded in the durable command log as an `acp`-origin `commands` row tied to the local session:

- The row carries the terminal id from its insert, so the id the agent holds resolves to exactly one command.
- Output streams into `command.stdout`/`command.stderr` events, which also fan out live on the `commands.{id}` WebSocket topic (same payload shape as gateway commands).
- The row is finalized with the exit status.
- Agent shell activity is therefore visible in `acps logs`, command history, and live subscriptions alongside operator-submitted commands.

### Session Stream

Finalizing a terminal appends one `terminal.finished` event scoped to the local session, carrying the terminal id, the command id, the cwd, the terminal status, the exit status or signal, the duration, and the newest 8 KiB of output. A transcript replayed from `GET /v1/sessions/{id}/events` fills a tool call's `{ "type": "terminal", "terminalId": ... }` item from that one row, and follows either id into the command log routes for the untrimmed stream, the terminal id through the `terminal_id` list filter. Terminals that fail to spawn or fail to start record the event too, so a tool call the agent already announced always resolves. The raw output chunk events stay unscoped on the command log. `docs/specs/state-logging.md` holds the payload table.

The argv decides how the request is executed. A `terminal/create` that carries `args` execs `command` as the program with that argv exactly. A `terminal/create` with an empty `args` runs the whole `command` string through `[workspace].default_shell -c`, the same interpreter the command gateway runs operator commands under. That is how agents which send a full shell line (pipes, operators, quoting) in `command` execute as they intend. Both forms pass through the same sandbox wrapper, and the command log records the agent-requested command line either way.

Two consequences follow from argv presence being the selector:

- A `command` whose program path contains whitespace is shell-interpreted when `args` is empty, so `/opt/my tool/run` is word-split. Send such a program with a non-empty `args` array to select exact exec.
- A `command` that is empty or whitespace only is refused with an invalid-params error, before any command row or child process exists.

### Terminal Ownership

- A single owning task per terminal holds the child process and pumps output chunks while selecting over natural exit and a kill channel.
- The per-bridge registry is keyed by (session id, terminal id) and holds only shared endpoints: output buffer, exit watch, kill sender.
- `terminal/output`, `terminal/wait_for_exit`, and `terminal/kill` never contend for the process; concurrent waiters all resolve from one exit publication.
- After the child exits, the owner drains the remaining pipe output before finalizing the command row and publishing the exit status. The drain is bounded by the same post-wait budget as the command gateway, so a detached descendant holding the pipes open cannot wedge the task.
- A `terminal/wait_for_exit` response therefore guarantees the output visible through `terminal/output` and the command log is complete.
- `terminal/kill` keeps output readable until `terminal/release`, which drops all terminal state; later calls on the id return resource-not-found.
- Kill-intent exits, meaning `terminal/kill`, release of a running terminal, or the shutdown drain, finalize the command row as `cancelled` with no exit status, mirroring operator cancel in the command gateway. Natural signal deaths (OOM kill, segfault) finalize as `failed`.

### Output Limits

Output honors `outputByteLimit` in the spec's direction: truncation drops the oldest bytes and retains the newest, cut at a UTF-8 character boundary.

- The in-memory buffer is trimmed to the limit as chunks arrive, not at read time, so a chatty command the agent never polls cannot grow daemon memory.
- When the agent omits `outputByteLimit`, a 1 MiB default cap applies.
- Agent-supplied limits are clamped to a 10 MiB ceiling, so a huge requested limit cannot re-open unbounded buffering.
- The full untrimmed stream still flows to the durable command log.

### Working Directory, Environment, And Shutdown

- A `terminal/create` that omits `cwd` defaults to the session's recorded cwd, falling back to the workspace root when no session state is attached.
- Every cwd, defaulted or explicit, must resolve inside the workspace.
- Terminal children run under the same sandbox profile as the supervised agent.
- They receive a clean session environment: managed `PATH` and `HOME` plus the env vars from `terminal/create`, never the `[agent].env` provider secrets injected into the agent process.
- Bridge shutdown (including the crash-monitor path) kills and releases every live terminal and closes the registry.
- A `terminal/create` racing shutdown is refused and its child killed, so nothing escapes the teardown.
- Terminal children have their own process groups, so the agent-process-group kill alone would orphan them.

## Client filesystem

`fs/read_text_file` and `fs/write_text_file` operate on paths confined to the session workspace:

- Absolute paths from the agent must resolve inside `[workspace].root` through the same link following and escape refusal as the workspace API.
- Reads honor the optional 1-based `line` offset and `limit` line count and are capped at 10 MiB.
- Writes are atomic write-throughs and record a durable `fs.write` event with source `acp`.
- Headless, there are no editor buffers, so disk is the truth on both methods.

## Sessions

The bridge maps runtime session operations to ACP methods where supported:

- create
- list
- load
- resume
- fork
- close
- delete
- prompt
- cancel
- set model or mode config options

If an agent's advertisement omits an optional capability, the corresponding runtime operation fails with `StackError::AgentUnsupportedCapability` (HTTP 501, `error_code = "agent.unsupported_capability"`). The bridge gates each optional ACP session method by checking the capability snapshot before dispatching:

- `session/list` requires `supports_list_sessions`
- `session/load` requires `supports_load_session`
- `session/resume` requires `supports_resume_session`
- `session/fork` requires `supports_fork_session`
- `session/delete` requires `supports_delete_session`

Capability flags are read from the ACP `initialize` response: `loadSession` on the top-level capabilities object, and `sessionCapabilities.{list,resume,fork,close,delete}` for the rest. Further gates:

- Image, audio, and embedded-resource prompt blocks require the matching `promptCapabilities` flag.
- HTTP and SSE MCP declarations require `mcpCapabilities.http` and `mcpCapabilities.sse`; stdio has no dedicated flag and requires at least one advertised MCP capability.
- A declaration the advertisement does not cover is dropped from the session rather than failing it (see [MCP Servers](#mcp-servers)); an MCP transport variant the runtime does not model is still a hard failure.
- Forking at a prompt breakpoint requires a session cursor for that prompt or a `fork_point = "jetbrains-air"` catalog declaration. An agent with neither is limited to current-head fork.
- Unsupported combinations fail locally before a request is dispatched.

The bridge code lives in `src/runtime/agent/acp_bridge.rs`.

### Session Cursors

The bridge advertises `clientCapabilities.session.cursors` at `initialize`, so an agent that implements session cursors announces them with `cursor_update`.

- ACP v1 never reports a prompt to its sender, so the position just before a prompt is the one `after` the last entity the client held when the prompt was sent: the last agent message, agent thought, user message, tool call, or compaction the agent reported with an id.
- The first announcement of a cursor whose `capabilities.fork` is set and whose anchor names that position, arriving during the prompt's turn, is the prompt's fork point. A turn that settles successfully records it on the turn's `prompts` row as `cursor_id`. A cursor anchored anywhere else is left unrecorded.
- An agent can also return the prompt's cursor id on its `session/prompt` response as `_meta.acpStack.promptCursorId`. A turn that settles successfully records that id as `cursor_id` ahead of any announced one, so a session's first prompt and the first prompt after a re-attach, which have no anchor, get a cursor too.
- Cursor updates outside a live turn, including those a `session/load` replays, and later patches to an announced cursor leave the recorded ids unchanged.
- An adapter declaring `fork_keeps_cursors` in `data/agents.toml` names the same prompts by the same cursor ids in a fork, so a fork child's inherited prompts keep their cursors and acknowledgement. On any other adapter a cursor belongs to the agent session that announced it, so inherited prompts carry none, and keep their acknowledgement only on an adapter with a declared fork-point dialect.

### Fork Points

A breakpoint fork ends just before the named prompt, and the public `message_id` is always an acp-stack prompt message id. The point is sent to the agent as:

- the standard `cursorId`, when the named prompt has a recorded cursor;
- otherwise the adapter's catalog-declared dialect, `fork_point` in `data/agents.toml`.

The two are never sent together. An agent that answers a cursor fork with `-32602` (invalid params) no longer holds the cursor: the fork is retried once at the dialect's point, and the stored cursor is dropped when that retry succeeds. When the adapter declares no dialect, the dialect names no point for the prompt, or the retry fails, the original error is returned.

The one dialect is `jetbrains-air`, which sends `_meta.jetbrains.air.fork = { version = 1, messageId }`. The adapters on it (`claude-agent-acp`, `codex-acp`) resolve the id against their own transcript and keep the point it names, so acp-stack sends the agent message id anchoring the turn before the named prompt. Naming the first prompt of a session is refused: there is no preceding turn.

The anchor is the `messageId` of the last `agent_message_chunk` of a turn, kept on the turn's `prompts` row as `agent_message_id`. An adapter that emits no message id on its chunks leaves no anchor, and a dialect fork at the turn after it is refused.

A prompt is acknowledged, and so accepted as a breakpoint, once its turn settles with a recorded cursor, or on the `jetbrains-air` dialect once its turn settles at all, because the settled turn is what produces the anchor the fork point is translated from.

### Fork History

An adapter answers `session/fork` with the new session id and continues the fork from its own copy of the history; `session/load` is the method that streams history back as `session/update`. acp-stack therefore writes the child's durable history itself once the fork is confirmed: the parent's conversation rows and prompt rows up to the point the adapter cuts at. A head fork dispatched during a turn holds the turns settled before it, matching adapters that fork from their last settled turn. See [Fork Inheritance](../state-logging.md#fork-inheritance) for the carried rows.

### Session Attachment

The bridge records every agent session id it opens, through `session/new`, `session/load`, `session/resume`, and `session/fork`, and drops the ones `session/close` and `session/delete` retire. The set lives with the bridge instance, so a restarted agent starts with none of them.

`session/prompt` is dispatched for an attached session. A prompt for any other session re-attaches it first, preferring `session/resume` over `session/load` and failing with `StackError::SessionReattachUnsupported` (HTTP 501, `error_code = "session.reattach_unsupported"`) when the agent advertises neither.

An adapter that rejects a `session/prompt` gets its own error text logged locally at `warn` with the method and agent session id. The persisted prompt row keeps its static sanitized message.

Sessions learned from `session/list` are persisted only when their CWD is an existing directory under `[workspace].root`. Load, resume, and fork recheck the stored CWD before passing it back to the agent. Explicit load/resume CWDs update local session state after the agent accepts the call.

ACP session lifecycle calls pass CWDs as paths because ACP has no directory-handle transport; the runtime revalidates those paths immediately before each call.

`session/close` is surfaced as history-preserving close in `acp-stack`; it keeps local session history intact. `POST /v1/sessions/{id}/detach` sends the same `session/close` for a session the running adapter has attached and leaves the row `available`, so the next prompt re-attaches it through `session/resume` or `session/load`. `session/delete` (`POST /v1/sessions/{id}/delete`) is the destructive counterpart:

- The runtime hard-deletes the local session row together with its prompts and per-session events at once, whatever Agent owns the session and whether or not it runs.
- The owning Agent removes the session from its own history through `session/delete`, sent at once when that Agent is running and otherwise when it next runs, up to three attempts.
- Permission log rows stay in the durable security log, and the external log mirror is upsert-only, so mirrored rows are not retracted.
- Repeat deletes and unknown ids succeed silently, matching ACP's idempotency requirement.

### Subagent Sessions

An agent that sees the `subagents` client capability may create child sessions and announce them on a parent with the unstable `subagent_update` session update. The bridge handles them as follows:

- The first `subagent_update` naming a child writes the child's local session row under the parent's target and a `session.subagent_announced` event on the parent. Every `subagent_update` is also stored verbatim on the parent.
- The notification worker records an announcement before the agent's next message is dispatched, so the child's first agent-to-client request resolves to its row. The child's own updates and requests then route like any session's.
- Each `subagent_update` is a patch: an omitted field keeps the stored value, `null` clears it, a value replaces it. The `cancel` capability is the only control a child grants.
- A patch is ignored, though still stored, when it names the parent itself, the root of the parent's tree, a child of another parent, a session a client prompted, or a session with subagents of its own.
- `session/load` and `session/resume` of a root run inside an attach window in the notification worker's queue, opened before the request is sent and closed in the ordered answer callback. Opening it withdraws the subagents' live state and grants, as does a failed attach. For a load, the answer is also the boundary between replayed history and current state. A grant reported during a resume is current but becomes usable only once the resume succeeds.
- Client-side restrictions, cancel, and wind-down are described in [Subagent Sessions](../runtime.md#subagent-sessions). ACP close and delete go to the root only; the agent ends its children's work with it.

### Session Resume Capability Matrix

`data/agents.toml` declares no per-agent overrides for `session/list`, `session/load`, `session/resume`, or `session/fork` itself, so every supported agent reports the same status: discovered at runtime from the agent's `initialize` reply. The catalog declarations are the per-adapter `fork_point` dialect, which shapes how a `session/fork` at a message id is sent and reported (see [Fork Points](#fork-points)), and `fork_keeps_cursors`, which keeps a fork child's inherited prompts nameable by their cursors (see [Session Cursors](#session-cursors)).

"Discovered" means the runtime trusts the value advertised by the agent's `initialize` response. When an agent reports `false` (or omits the flag), the matching `POST /v1/sessions/{id}/{load,resume,fork}` route returns HTTP 501 `agent.unsupported_capability`, and the operator-facing alternative is to create a fresh session. The per-agent live behavior of these capabilities is captured in `docs/agents/{agent}.md`.

## Streaming

ACP `session/update` notifications are persisted as durable events and published to WebSocket subscribers. Explicit `type: "diff"` tool-call content is also reduced into the bounded process-local snapshot returned by `GET /v1/sessions/{id}/changes`; no diff is inferred from tool kind, locations, filesystem calls, or Git. Prompt submission returns quickly with a prompt id; clients can follow live updates or poll durable prompt state.

A notification is persisted against the local session row its agent session id resolves to. Notifications an adapter sends for a new session between the `session/new` or `session/fork` response and the insert of that row are held, then written in arrival order once the row exists and before the create or fork call returns. Holding is capped at 256 updates per session and 1024 across sessions; an overflowing session, or a create or fork that fails after the agent answered, discards its held updates with one warning naming the agent session id and count.

An accepted prompt, including a slash command submitted through the commands route, is recorded on the same stream as a `user_message_chunk`, one event per content block. It is written after the previous turn's notifications have drained and before the ACP request is dispatched, so each user turn sits between the agent output of the turn before it and its own. See the user-prompt entry under Session Update Events in `docs/specs/state-logging.md` for the row shape.

Two derived events are lifted out of the verbatim `session.update` stream when the payload shape is recognized:

- `usage.reported`: standard ACP context-window/cost snapshots plus recognized legacy token usage.
- `tool.execute`: a `tool_call`/`tool_call_update` block whose kind is `execute`, meaning a shell run the agent performs through its own built-in tools rather than client terminals. The command line is extracted from `rawInput.command` when present.

A turn's `PromptResponse.usage` (ACP's unstable end-turn token usage) is recorded as a `prompt.usage_reported` session event once the turn settles. See Prompt Lifecycle Event Kinds in `docs/specs/state-logging.md`.

Other projections off the same stream:

- Standard `session_info_update` notifications patch the local session title and preserve agent timestamps and metadata in the session record.
- `available_commands_update` notifications replace the session's stored slash-command list (latest-wins, including an empty list) as a compact bounded projection of `name`, `description`, and the unstructured input hint. Per-command `_meta` is dropped, no derived event is emitted, and the verbatim `session.update` row remains the source of truth.
- The stored list reflects the last advertisement only, so it may be stale until the agent re-advertises. Agents also accept commands they never advertised, so the runtime never validates prompt text against it; `POST /v1/sessions/{id}/commands` reports an advisory `advertised` flag instead.
- `tool.execute` fires on every update that states the execute kind. ACP only requires `kind` on the initial `tool_call`, so completion transitions typically remain visible only in the verbatim rows.

## Permissions

ACP permission requests flow into the same permission system used by mediated commands. The durable wait runs outside the ACP dispatch loop, so other updates and requests continue while a decision is pending. Protocol cancellation atomically cancels a still-pending permission and returns the standard request-cancelled error; an operator or timeout decision that wins the race is returned normally.

Cancelling a session settles its still-pending requests as `cancelled` and answers the agent with the cancelled outcome, which is what lets an agent parked on a permission end its turn. The sweep runs for as long as the runtime waits for the turn to settle, so a request raised after the cancel notification is answered in kind.

`[permissions].acp_prompt_action = "approve"` answers agent-raised requests as they arrive, for runtimes that operate unattended:

- The request is recorded and decided approved in one step, with `policy` as the deciding principal and `auto-approved by policy` as the reason, so the durable trail separates it from an operator decision and from a timeout.
- The agent is answered with an option it offered, chosen the way an unattended grant always is: the first `allow_once`, else the first `allow_always`. An agent that offered no such option leaves nothing to select, so that request is answered with the cancelled outcome at once and records no permission row.
- Such a request is terminal before the call returns, so it carries no expiry and never appears in the pending queue.
- Mediated command requests are unaffected: they wait for a decision under every value of this setting.
- Requests are answered on arrival whether or not a cancel is in flight, so under `approve` the cancelled-outcome sweep above has nothing of its own to answer: the agent ends its turn on the `session/cancel` notification rather than on a permission answer.

## MCP Servers

Configured MCP servers are attached to ACP sessions when the agent and SDK support session MCP configuration. Secret refs for MCP env vars and headers are resolved at attach time; the resolved values stay out of logs and API responses.

Servers whose transport the running agent's advertisement omits, and servers referencing a secret that is not set, are skipped for that session. Create, load, resume, fork, and a prompt's re-attach proceed with the remaining servers. Each skip is recorded as a session-scoped `mcp.session_skipped` event at level `warn`, whose `skipped` entries carry the server `name` and a `reason`:

- `unadvertised_capability`, with the `capability` the agent would have had to advertise.
- `missing_secrets`, with the unset ref names in `missing_secret_refs`.

Session create applies the same routing in a fixed order: `agent.mode`, then the configured model, then `agent.effort`, and finally every `[agent.config_options]` entry. `agent.effort` maps to the agent's `thought_level` config option and applies after the model, since adapters advertise effort levels per model. Codex with OpenRouter pins `agent.effort` in `~/.codex/config.toml` (`model_reasoning_effort`) at provisioning and skips the ACP set. `agent.mode` resolves against `config_options` first; an agent that advertises modes only in the `session/new` `modes` field has the value applied through `session/set_mode` instead. That native set applies once at create and is not carried in the config-option snapshot below.

Boolean-kind options get native boolean payloads; selects get value ids. A value the `session/new` response already reports as current, including its current native mode, is not set again. A configured model the `session/new` config options lack verbatim is resolved as `acps agent set` resolves it, under the agent's native provider id. When the options lack the configured value, or the resolved model, the set is skipped. The session proceeds on the agent's default, and a `session.capability_ignored` event (level `warn`) records the omission. A failure from setting an option the agent did advertise remains a hard error.

The bridge advertises the `session.configOptions.boolean` client capability at initialize, so agents may shape options as native boolean toggles instead of two-value select fallbacks. The typed mode/model/effort lanes match select-kind options only, so a boolean option carrying a typed category leaves its select twin untouched.

The runtime keeps a per-session config-option snapshot, owned by `src/runtime/agent/config_options.rs`:

- Seeded from `session/new` at create.
- Replaced from each `session/set_config_option` response; an empty response list is ignored, since lax adapters carry the refresh only in notifications.
- Replaced from `config_option_update` notifications, which the session sink projects into `sessions.metadata_json` beside the available-commands snapshot.

The snapshot backs `GET/POST /v1/sessions/{id}/config-options`; the verbatim `session.update` events remain the source of truth.

Discovery probes follow the same sequencing. The provisional session created for `GET /v1/models`, `GET /v1/agent/config-options`, and the CLI effort validation applies the requested or configured model through `session/set_config_option` before its options are read, so the per-model values (reasoning effort above all) describe that model rather than the one the harness booted with. The model set and `session/new` share one timeout budget. The set is skipped for a harness that reads its model pin from on-disk config and for a model the session already sits on; an unadvertised value or a rejected set leaves the `session/new` response as the answer and is logged.

Both option sets stay available to the caller. Post-set options are overlaid onto the `session/new` set by option id, so an adapter answering with only the options its change touched keeps the rest of the advertisement. Model and mode values, which the agent offers independently of the applied model, are read from `session/new` itself; reasoning-effort levels are read from the overlay. Paths that validate or list models rather than describe one, such as `POST /v1/agent/switch`, the native-config import, and model resolution in `acps agent set`, apply no model at all.
