# Runtime

The runtime starts from config, prepares local state and secrets, and launches the configured ACP agent. It exposes two surfaces: the public API/WebSocket, and an internal local socket for keyless local `acps` routes.

## Supervisor

The supervisor owns the configured agent process. It starts the agent with:

- the configured command, args, cwd, and restart policy
- a scrubbed environment with managed `PATH` (the managed Node.js `bin`, then `~/.local/bin`, then the daemon's `PATH`) and the runtime user's `HOME`; `[agent].env` cannot override these reserved keys
- secret values listed in `[agent].env` and each selected active-provider credential bundle

When `[workspace.sandbox]` is enabled, the agent process and mediated shells launch inside an isolation backend. The backend masks the daemon's secrets, config, state, and control socket from the workload. It runs as the same user as the daemon, so the managed `HOME`, `PATH`, and workspace are unchanged; only the runtime's own sensitive paths are hidden. See [security.md#sandbox](security.md#sandbox).

### Network-isolated spawns

With a `network-provider` extension declared (unshare backend only; see [extensions.md](extensions.md#type-network-provider)), each wrapped spawn is supervised by the hidden `acps __sandbox-supervise` process. The daemon spawns it in place of the direct `unshare` chain. With no declared instance, host networking keeps the direct chain unchanged.

The supervisor:

1. Creates a private sync socketpair. Spawns the existing `unshare` chain with `--net` added. Injects the runtime-only `--sync-fd` into the in-namespace `__sandbox-exec` helper.
2. Waits for the helper's readiness byte, sent after tmpfs masking and before the privilege drop. The byte proves the namespaces exist. It then opens `/proc/<unshare-pid>/ns/net` and holds the fd for the whole spawn. This keeps the namespace alive without bind mounts and stays valid through teardown. It also opens and revalidates a pidfd for the blocked helper. Later direct workload signals use that stable handle rather than a reusable numeric PID.
3. Runs provider `setup` beneath an internal process-group monitor. It writes the release byte only on exit 0. Otherwise the helper sees EOF and exits without ever executing the workload; the exit path stays fail-closed, including on timeout. A private liveness socket ties the monitor to the sandbox supervisor. Supervisor death kills the complete in-contract provider process group, even under SIGKILL.
4. Waits for the workload with stdio passed through untouched. For agent spawns, that stdio is the ACP transport. Signal and teardown handling:
    - SIGINT/SIGTERM are forwarded to the workload directly, and also to `unshare`, which ignores them while waiting for its child.
    - The first forwarded signal arms a short grace window that escalates to SIGKILL on the chain, so shutdown can never hang.
    - Teardown runs while the namespace fd is still open. A shutdown signal arriving during teardown does not abort it: a cut-short teardown would guarantee a host-side resource leak. Teardown is bounded by the provider timeout only. The supervisor still exits with the workload's already-recorded status.
    - The chain carries `PR_SET_PDEATHSIG`, so even a SIGKILL of the supervisor cannot orphan `unshare` or the workload.
5. Mirrors the workload's exit code or signal exactly:
    - A teardown failure after a successful workload exits with code 121.
    - A setup failure exits with code 120.
    - A failed workload keeps its own status, with the teardown error reported on the diagnostic channel.
    - SIGKILL of the supervisor closes the namespace fd, triggers the provider monitor's group kill, and kills `unshare`; `--kill-child` then reaps the workload.
    - Provider host-side resources not tied to namespace or process destruction are reconciled by the provider itself.

#### Diagnostics And Scope

- The supervisor's diagnostics, and provider stderr in `daemon` mode, are written to a daemon-stderr fd the spawn sites install at fd 3. They never enter a mediated command's captured output.
- Namespace lifetime is strictly per wrapped spawn. There is no session- or workspace-scoped namespace registry.
- The provider contract and configuration are specified in [security.md](security.md#network-isolation-unshare-only).

### Lifecycle

- Transitions are recorded in durable state and published to live subscribers.
- After a successful spawn, the supervisor retains a sanitized provider/alias/revision snapshot for restart detection. It clears the snapshot on stop or exit.
- Agent start, stop, and restart are admin operations.
- With `restart = "on-crash"`, an unexpected ACP subprocess or connection exit records `agent.exited`, whose `stderr_tail` holds the adapter's last stderr lines and whose `exit_status` or `signal` says how the process ended, schedules a bounded restart, and relaunches with the same resolved config and environment used for the prior successful start.
- `restart = "never"` leaves the process stopped.
- Planned stop, restart, and daemon shutdown do not trigger crash recovery.

### Automatic Start On Session Requests

- Session requests that need the ACP bridge (`create`, `load`, `resume`, `fork`, `prompt`) start the configured agent themselves when the supervisor is stopped. A host that has only ever run `acps serve` needs no out-of-band `POST /v1/agent/start`.
- The same path brings the agent back after a crash.
- A request arriving during an in-flight start waits for it to settle instead of spawning a second agent.
- A supervisor that is stopping or updating, and any target configured with `restart = "never"`, still answer `agent.not_running`.
- Configuration, secret, and initialize failures surface unchanged.

### Readiness

- Readiness scans recent `agent.started` lifecycle rows for live Unix process groups whose PID is not the currently supervised process.
- A match is reported as an orphaned agent or adapter process group and degrades `/v1/health/ready`.

An adapter holds only the sessions its own process opened, so the runtime tracks which agent session ids the live bridge has attached through `session/new`, `session/load`, `session/resume`, or `session/fork`. A prompt for a session outside that set re-attaches it first: `session/resume` when the agent advertises `sessionCapabilities.resume`, `session/load` when it advertises `loadSession`, and `501 session.reattach_unsupported` when it advertises neither. The re-attach uses the stored session cwd and the admin-configured MCP servers, and writes the same `session.resumed` or `session.loaded` event and `active` status the explicit routes write.

After an automatic relaunch, clients use `GET /v1/sessions/{id}/snapshot` to recover local state, and call `POST /v1/sessions/{id}/resume` when they want the attach to happen before their next prompt (see [acp-bridge.md](acp/acp-bridge.md)).

## Agent Installation

Supported agents are declared in the embedded catalog. Entries may be native ACP agents or adapter-backed agents. Adapter entries either install separate harness and adapter steps or declare that the harness is provided by the adapter package.

An operator `[agent.adapter_override]` block makes the effective entry adapter-backed regardless of catalog kind:

- The harness keeps its catalog install/update under the `harness` step.
- The operator's adapter installs under the `adapter` step.
- npm/github override installs join managed update.
- Shell-only overrides are skipped unless `update.shell_rerun` is set.

Adding an override to an agent first installed as a native entry relabels its expected steps. `acps agent check` then reports the harness not installed until the next install or update re-runs the idempotent recipe.

### Installer Behavior

- refuse unsupported catalog entries
- install into runtime-managed paths
- unpack a GitHub Release archive declared as a directory bundle whole into `~/.local/lib/acp-stack/bundles/<binary>/releases/<tag>/`, link its executable into `~/.local/bin`, and keep the new release plus the one it replaced
- verify declared executables after install
- record install outcomes for operator inspection
- never receive provider API keys

Pinned installs use catalog metadata when available. Floating installs use the catalog's preferred install path.

A pin (`[agent].harness_version`, set by `acps init --agent-version`) applies to the agent CLI only; the ACP adapter always installs its latest release. The github lane fetches the pin as a release tag exactly as written (`v1.2.3`, or `rust-v0.46.0` where the project tags that way). When GitHub has no release under that tag and the pin is a version with or without one leading `v`, the lane asks once for the other spelling, so `1.2.3` and `v1.2.3` both reach a release tagged either way. The npm lane installs the pin as the package version with one leading `v` dropped when a digit follows it, so `v1.2.3` and `1.2.3` both install `1.2.3`. A CLI with neither lane, one installed only by the vendor's script or bundled inside its adapter, refuses a pin with `agent.version_unsupported`.

### Path Fallback

- Each install field walks its declared paths in priority order: shell → npm → github_release when floating; github → npm when pinned.
- Every attempt is recorded.
- When several paths fail or are skipped, the surfaced error enumerates each path with its own failure (`shell: …; npm: …; github: …`) instead of reporting only the last path tried.

Executable verification applies to each path's result and to the final `[agent].command` check. It goes beyond resolving the file on PATH:

- The file must carry an executable format: ELF, Mach-O, or a `#!` interpreter line.
- It must survive a `--version` spawn probe that judges spawnability only.

A stub left by a blocked package postinstall or a wrong-architecture download fails that path, and the chain advances. The probe runs with the same scrubbed installer environment (provider API keys stay out). It runs only after any declared `expected_sha256` or asset checksum has been verified.

With a declared `expected_sha256` pin:

- Step-level verification is format-header-only. A wrong-architecture binary then fails the whole install in final verification rather than failing its path.
- The `--version` spawn probe runs once, after the pin check, in final verification. Only a binary that passes the operator's pin is executed.

Pre-existing binaries follow the same gate:

- One that fails the gate reads as absent, including on resumed `agent_install` steps, and is reinstalled.
- One that fails its integrity pin is refused execution. It errors on the spot, or, on a resumed step, reads as absent so the reinstall can surface a still-mismatching pin in final verification.
- One acp-stack did not install is found by resolving each binary the install lays down the way spawning resolves it (managed Node `bin`, then `~/.local/bin`, then `PATH`). `acps init` then keeps or replaces the agent CLI as `--existing-agent` chooses and always replaces the ACP adapter with its latest release (see [init.md](init.md)).

### Ownership

- Every successful step records the binary it left in `installer_runs.path` and `installer_runs.sha256`: init, `acps agent install`, `POST /v1/agent/install`, and updates. An apt update records neither.
- A resolved binary is acp-stack's when it links into `~/.local/lib/acp-stack/bundles/`, or when a `ran` row for the same agent and step recorded that path and sha256.
- A binary the operator chose to keep is recorded on a `kept` row with its path, sha256, and probed version. Version reports read the newest `ran` or `kept` row per step, and managed update skips a step whose newest such row is `kept`.
- Installs recorded before these columns existed carry neither, so their binaries read as not acp-stack's and a later init replaces them with the configured `[agent].harness_version`, else with the latest release.

### Install Environment

Install steps run with a scrubbed environment:

- the managed `PATH` plus the destination directory, `HOME`, `LANG`, and the non-interactive hints
- `[agent].env` values, with the former keys reserved

Every variable above is forwarded; one more is computed on the spot: `npm_config_python` is set to the path `python3` reports as its own executable, so node-gyp's repeated `python3` spawns bypass version-manager shims. A registry entry that needs a different interpreter can still override it through `[agent].env`.

### GitHub Request Pacing

- Install-flow requests to `api.github.com`, covering release resolution and asset download, including `acps agent check`, share a process-wide pace with a minimum interval between requests.
- A cooldown circuit opens when GitHub answers with a rate-limit response: 429, or 403 with an exhausted quota or a `Retry-After` header. The circuit honors `Retry-After`/`X-RateLimit-Reset`.
- Waits beyond a hard cap surface as a typed rate-limit error instead of blocking indefinitely.
- This keeps install retry loops on shared-egress-IP hosts from burning the unauthenticated GitHub quota.
- `acps update` does not go through this pacing.

## Managed Node Runtime

The runtime installs and owns one Node.js major line, currently 26, for agents, installer shells, and dependency install actions. Any release on that line satisfies it, and it resolves ahead of any host Node on every runtime `PATH`.

- Location: `~/.local/lib/acp-stack/node`, outside every sandbox-masked path, with `current` pointing at one release under `releases/`. `~/.local/bin/{node,npm,npx}` link to `current`, replacing earlier symlinks; a regular file at those paths stays.
- npm global prefix: `~/.local`, set in each release's bundled npm config, so `npm -g` bins land in `~/.local/bin` and survive a release swap.
- Install: fetches `latest-v26.x/SHASUMS256.txt` from nodejs.org, downloads the Linux x64 or arm64 archive, and verifies its SHA256. It checks that the unpacked `node --version` reports the managed major, then swaps `current` atomically. A mismatched checksum fails with `node_runtime.checksum_mismatch` and leaves `current` unchanged. The previous release is kept and older ones are pruned.
- A present release on the managed major needs no network: every later ensure is a local check.
- One lock file in the root serializes `acps serve`, `acps init`, and every CLI or worker process that installs.

### When It Runs

- `acps serve` takes the lock before its listener binds and installs in the background, so the API is up immediately. Agent spawns wait on the lock and never install; installer and dependency runs wait on it and retry a failed install.
- `acps init` ensures it before the agent install step, and every agent install, agent update, and dependency apply ensures it first.
- `acps node ensure` runs the same ensure on its own, with no config or state database, so a provisioning step can install Node before `acps init` and leave the init ensure a local check.
- An install failure is logged and the work proceeds on whatever Node is on `PATH`. A recipe that needs Node declares it in `required_tools`, so on a host with no Node at all it fails with a typed prerequisites error.
- A failed install of any kind (unreachable dist, checksum mismatch, or a build that will not run) is retried by the first ensure at least 10 minutes later, across serve restarts; earlier ensures return the recorded failure without touching the network. A failed `acps node ensure` is not recorded, so the ensure in `acps init` attempts the install itself.
- Linux x64 and arm64 get the managed runtime. Other platforms log a warning and use the host Node.

### Readiness

`/v1/health/ready` carries a `node` object whose `status` is `unmanaged`, `pending`, `ready`, `unsupported`, or `failed`. Only `failed`, meaning the startup install failed and no managed release is present, degrades readiness. A later successful install from any installer entry reads as `ready` without a restart.

## Init

`acps init` creates or validates config and state, initializes encrypted secrets, and generates API keys when absent. The full operator-facing sequence, covering agents, skills, providers, workspace sources, MCP servers, agent environment, dependency install actions, edge profiles, and testflight, is documented in [init.md](init.md) under Flow.

The init step machine is resumable:

- A resumed run skips completed work whose result still exists.
- Incomplete or failed work is retried.
- Existing config and API keys are preserved unless the operator explicitly resets the instance.

## Provider And Model Resolution

Provider ids are resolved through the provider metadata for the configured agent.

- Starts, restarts, installs, model discovery, and agent tests share one environment resolver for generic refs and provider bundles.
- Equal values for a shared env name are deduplicated; different values fail without exposing them.
- Mapped models and modes are validated against ACP-advertised session config options where the agent exposes them.

### Credential Precedence

- A catalog credential that covers an env var wins over a bare `[agent].env` ref of the same name. The bare ref is skipped and the catalog value is injected, so a managed rotation takes effect without touching the flat store.
- Templated `VAR=...` entries keep flat-store semantics.
- Custom providers inject their configured `api_key_ref` from the catalog credential stored under their provider id, falling back to the flat store.
- When the key is absent from both stores, agent start fails with an error naming the provider and ref.

Custom providers are accepted only for agents that support them. Custom model ids are operator-supplied and remain outside `acp-stack` certification.

Agent-owned config files are written before canonical config changes are committed. If provisioning fails, the canonical config keeps its last committed state.

### Provider Request Proxy

`ACPS_PROVIDER_HTTP_PROXY` sends every request acp-stack itself makes with a provider credential through that HTTP proxy. The provider model-catalog fetch is the one such request.

- Loopback destinations (`localhost`, `127.0.0.0/8`, `::1`) bypass the proxy.
- A proxy refusal is the result. The request never falls back to a direct connection, and a value that does not parse as a proxy URL fails the request.
- Only these requests read the variable. Installs, release fetches, workspace sources, logging delivery, and the agent with its child processes keep their own routing.
- Unset or blank leaves routing unchanged.

## Native Agent-Config Import

Supported Agent user-global configs are imported as configuration meaning, not byte-preserving copies.

- Inspection removes every `acps`-managed or `acps`-controlled path from the native residual.
- Compatible selected provider, model, and MCP candidates pass through the canonical config validation and secret-reference paths.
- Compatible candidates left unselected keep the current canonical value.
- Credentials, login state, permission and sandbox controls, and managed fields whose mapping would lose information remain blocked.
- The unmanaged residual replaces the prior unmanaged settings. The normal headless provisioner then overlays canonical managed values.

Existing-instance apply is serialized through the agent-config mutation file lock. The lock is held by native config import/cancel, `acps agent set`, agent lifecycle transitions, config import, and hosted-init apply. Other config writers proceed independently of the lock.

### Apply Behavior

- Apply checks restart blockers before touching live files.
- A blocked import stages the entire transaction in the owner-only operation journal.
- Immediate apply stops the running primary agent when needed, snapshots canonical and native files, writes them atomically, and refreshes live state. On failure it restores the prior files and process.
- Pending apply and rollback phases are resumed from the journal after daemon restart.

### Journal Retention

- Terminal operations stay queryable for 24 hours, then journal and in-memory state are pruned.
- Cancel-of-applied rollback expires after 15 minutes. Cancellation after expiry returns `agent.native_config_rollback_expired`.

## Workspace And Files

The workspace API is rooted at `[workspace].root`. Request paths are workspace-relative; a download also takes an absolute path, read with the workload identity's credentials. The runtime rejects:

- traversal
- other absolute paths
- NUL bytes
- symlink escapes

Workspace operations support:

- metadata
- directory listing
- file read/write
- upload/download
- single-file delete

Writes are atomic where the host filesystem supports it. Mutations are logged and published to the workspace event topic.

## Workspace Sources

Workspace sources populate a new or empty destination under the workspace:

- Git code sources under `usr/code`
- local, HTTPS, or S3 data sources under `usr/data`

Materialization refuses:

- unsafe archives
- parent-directory traversal
- symlinks and hardlinks
- special files
- oversized entries

Each completed source drops a `.acp-stack-source.json` sentinel at its destination root. Init merges into existing content only when that sentinel matches; any other non-empty destination hard-fails with `workspace.destination_not_empty`.

## Command Gateway

The Command Gateway runs shell commands through the configured default shell inside the workspace boundary. It:

- applies permission policy before execution
- streams output to live subscribers
- persists bounded output
- supports cancellation and timeouts

On Unix, the validated CWD is rebound through a verified directory handle at spawn time.

### Persisted Output

- Chunks are command-scoped events with stream name, sequence number, timestamp, event id, and command id.
- Command rows track the latest output event, output byte count, and latest progress timestamp, so clients can reconnect and distinguish quiet work from a stalled runtime.
- The terminal lifecycle event (`command.exited`, `command.failed`, `command.cancelled`, `command.timeout`, `command.persistence_failed`) carries `command_id`, `status`, `exit_status`, `signal` (the signal name when the child died on one), `reason` (the redacted wait error, cut at 2048 bytes, when waiting on the child failed), and `duration_ms`.
- `command.spawn_failed` carries the same fields with `status: "failed"`, `exit_status`, `signal`, and `duration_ms` null, and `reason`, the redacted spawn error cut at 2048 bytes.
- Durable command state writes must succeed before side effects continue. Volatile WebSocket fanout remains best effort.

### Progress And Cancellation

- While a command is running, the gateway emits `command.progress` events every `[commands].progress_interval` when no output has reset the quiet timer.
- Cancellation produces a terminal `command.cancelled` event after the child process is settled.

### Permission Lifetime

- A command that reaches a terminal status while its permission request is still pending cancels that permission with a reason naming the cause (see the reason table in [state-logging.md](state-logging.md)).
- A permission request never outlives its command.
- The startup command sweep upholds the same invariant: it cancels dependent pending permissions in the transaction that fails the orphaned commands.

### Environment

- Only environment variables in `[commands].env_allowlist` are forwarded from the request.
- A managed `secret-environment` namespace is the one mechanism that puts secret-store values into command children: each entry resolves from its ref at spawn, beneath the request env ([extensions.md](extensions.md#capability-secret-environment)).

## Prompts

### Stale-Prompt Sweeper

A background task flips `pending`/`running` prompt rows to terminal `stalled` when no ACP `session/update` notification has touched the row within the configured thresholds, so an agent that crashed mid-stream or hung on an upstream call cannot leave rows in `running` forever.

Config under `[prompts]`:

```toml
[prompts]
stale_threshold           = "5m"
tool_call_stale_threshold = "1h"
sweep_interval            = "30s"
```

- Defaults are `5m` / `1h` / `30s`. An unset `tool_call_stale_threshold` is the longer of `1h` and `stale_threshold`; a set one must not be shorter than `stale_threshold`.
- While the turn has an open tool call, `tool_call_stale_threshold` applies instead of `stale_threshold`. An open tool call is a `tool_call` the agent announced since the prompt was submitted whose latest status is neither `completed` nor `failed`.
- The sweeper runs every `sweep_interval` from `acps serve`. The first sweep happens after one interval has elapsed, not immediately at boot, so startup reconcile settles first.
- The running agent's ACP session list is synced into local state when the agent starts and then every `sweep_interval` as read at that start (see `GET /v1/sessions`).
- Each flipped row also emits a `prompt.stalled` session event (see [state-logging.md](state-logging.md)).
- When the turn's ACP call later returns, its result (the agent's stop reason, or the error that ended the call, adapter exit included) replaces `stalled` and emits `prompt.stall_resolved`. A turn that acps cancels itself while stopping the agent stays `stalled`.

#### Re-Touch Path

- Every ACP `session/update` advances `updated_at` on the oldest in-flight prompt for that session.
- ACP notifications carry no `prompt_id`, so the session-scoped lookup is the best precision available. Concurrent multi-prompt sessions are not currently supported through this path.
- The `PromptsHealth` probe surfaced through `/v1/health/ready` and `acps status` reports the stuck-prompt count using the same thresholds, open tool calls included, so operators see stalled traffic before the next sweep cadence.

### Inference Failure Classifier

The agent's `session/prompt` call can fail when the underlying inference provider returns an HTTP error. The SDK surfaces that as an ACP error whose `Display` output embeds the upstream status text. A classifier sits between the SDK error and the persisted prompt row and decides whether the failure is `inference_5xx`, `inference_4xx`, or generic `agent_request`.

The classifier reads a status code (400 to 599) from the first of these that matches:

- A known provider code leading the message and followed by a colon (`roam_model_unavailable: <message>`), the shape Pi gives a failure that arrives inside a stream. The code's own status applies.
- `<provider> API error (<status>):` at the start of the message, the shape Pi gives an HTTP refusal from any provider.
- A status leading the message and followed by whitespace or a colon, the shape adapters that relay SDK errors verbatim produce (`403 status code (no body)`, `401: <body>`).
- A status after a prefix word: `status:`, `status code`, `status`, `HTTP`, or an `HTTP/<version>` status line.
- A canonical reason phrase (`Too Many Requests`, `Internal Server Error`, `Bad Gateway`, `Service Unavailable`, `Gateway Timeout`), taking a status right before the phrase and otherwise the phrase's own status.

#### Sanitization Contract

- The classifier returns `Classified { class, status_code: Option<u16>, reason_category: &'static str, provider_code: Option<&'static str> }`.
- Only the enum variant, the parsed `u16`, and `&'static str` labels drawn from fixed catalogs can flow out. The raw upstream message never reaches state, events, or API responses.
- Callers persist `reason_category` and, when present, `provider_code` directly into `prompts.failure_detail_json` and the `prompt.inference_failed` event payload.

The `reason_category` catalog is:

- `rate_limit` (HTTP 429)
- `internal_server_error` (HTTP 500)
- `bad_gateway` (HTTP 502)
- `service_unavailable` (HTTP 503)
- `gateway_timeout` (HTTP 504)
- `server_overloaded` (HTTP 529)
- `client_error` (any other 4xx)
- `unknown` (no status code parsed)

`provider_code` is the provider's own error code, matched exactly against a fixed catalog. It is read from the leading `<code>:` form or from the `code` of the JSON error object after `<provider> API error (<status>):`. The catalog is:

- `roam_invalid_request` (HTTP 400)
- `roam_context_length_exceeded` (HTTP 400)
- `roam_key_invalid` (HTTP 401)
- `roam_usage_exhausted` (HTTP 402)
- `roam_key_limit_reached` (HTTP 403)
- `roam_limit_reached` (HTTP 403)
- `roam_model_not_found` (HTTP 404)
- `roam_request_too_large` (HTTP 413)
- `roam_queue_full` (HTTP 429)
- `roam_server_error` (HTTP 502)
- `roam_model_unavailable` (HTTP 503)
- `roam_unavailable` (HTTP 503)

#### Class Mapping

- 500-range codes plus the 529-overloaded variant map to `FailureClass::Inference5xx` and HTTP 502.
- 400-range codes map to `FailureClass::Inference4xx` and HTTP 424.
- Anything else falls back to `FailureClass::AgentRequest` with `reason_category = "unknown"`.

## Sessions

### Session Status Lifecycle

A session row's durable `status` is `active` (attached to the running agent with recent work), `available` (known to the agent and promotable), or `closed` (terminal). `active` rows demote to `available` on agent stop, unplanned agent exit, daemon startup reconcile, the idle sweep below, and `POST /v1/sessions/{id}/detach`. A demoted session re-promotes to `active` through `session/load`, `session/resume`, or a new `session/prompt`; when the running adapter has not opened that session, the prompt re-attaches it through `session/resume` or `session/load` first. Each demotion appends a `session.available` event whose payload names the reason (`agent_stopped`, `agent_exited`, `daemon_restart`, `idle`, or `detached`).

### Idle Session Sweep

The same background task as the stale-prompt sweeper demotes `active` sessions with no `pending`/`running` prompt, no pending ACP permission request, and no prompt or session activity within the configured threshold, so DB-derived busy predicates (such as `EXISTS(sessions WHERE status = 'active')`) stay truthful between turns and across crash-shaped agent exits. Demotion changes only `status`: `updated_at` keeps recording last activity for list ranges and the status window.

Config under `[sessions]`:

```toml
[sessions]
idle_threshold = "30s"
```

- The default is `30s`. The sweep shares the `[prompts].sweep_interval` cadence, so worst-case demotion latency is `idle_threshold` plus one interval.
- The sweep compares stored wall-clock timestamps at scan time, so it fires correctly after a host suspend/resume.

### Subagent Sessions

A subagent session is a child session the agent announces on a parent through ACP `subagent_update`. It is a session row of the parent's target, linked to its parent and to the root of its tree.

- Subagent sessions are read-only to clients: prompt, commands, load, resume, fork, config-options, close, and delete answer `409 session.subagent_restricted`.
- Cancel reaches a subagent only while its agent grants `cancel` for it and the root is attached to the running agent with no load or resume of it in flight; otherwise it answers `409 session.subagent_cancel_unavailable`. A granted cancel sends ACP `session/cancel` with the subagent's id and settles its pending ACP permission requests at once; the agent reports the outcome through the subagent's work state.
- Loading or resuming the root withdraws its subagents' live state and cancel grants, and so does a failed load or resume. During a load, the subagent snapshots the agent replays before answering are stored as history and grant nothing; the snapshots after the answer are current.
- Closing the root closes every subagent session in its tree and settles their pending ACP permission requests as `cancelled`. Deleting the root deletes the tree.
- A subagent that reports `idle` with `stopReason: "cancelled"` has its pending ACP permission requests settled as `cancelled` with the reason `subagent-cancelled`.
- A subagent's updates advance the root's in-flight prompt, so a turn waiting on a subagent stays clear of the stale-prompt sweeper.

## Dependencies And MCP

### Dependency Declarations

- Declarations report whether expected tools, packages, runtimes, and MCP servers are present.
- Commands and runtimes are checked as executables on the managed `PATH`.
- User-scope install actions run on the managed `PATH`; `scope = "system"` actions escalated through sudo get sudo's `secure_path`.
- Package checks use local Linux package databases when available.
- Install actions run only when explicitly declared for a command dependency.

### MCP Declarations

- MCP server declarations are resolved at ACP session creation, load, or resume.
- Secret refs for stdio env vars and HTTP headers are resolved from the encrypted secret store at attach time.

### Readiness

- Readiness reports MCP declaration health.
- Stdio declarations check executable command availability and referenced secrets.
- HTTP declarations check referenced secrets without probing remote endpoints.

## Self-Hosting

The supported deployment shapes are Docker and systemd. Public exposure should go through Cloudflare Tunnel, Nginx, or Caddy. Runtime hardening remains enabled behind the edge.
