# Architecture

`acp-stack` is a Rust runtime with one CLI and daemon binary (`acps`) backed by shared runtime modules.

## Runtime Shape

```mermaid
flowchart LR
    Operator["Operator / remote client"] --> API["HTTP + WebSocket API"]
    Local["Local acps views"] --> LocalSocket["internal local socket"]
    API --> Runtime["Runtime services"]
    LocalSocket --> Runtime
    Runtime --> State["SQLite state"]
    Runtime --> Secrets["Encrypted secret store"]
    Runtime --> Workspace["Workspace"]
    Runtime --> Agent["ACP agent process"]
    Agent --> MCP["Configured MCP servers"]
```

## Subsystems

### API surfaces

- API: HTTP routes, WebSocket subscriptions, and client-facing contracts.
- Auth: API key validation, auth tiers, and request envelopes.
- Local listener: owner-only Unix-socket surface for keyless local `acps` routes.
- Bootstrap init: hosted init session API before normal keys exist. A typed server-frame surface (`src/cli/init/serve/frames.rs`) forwards raw init-flow signals as `signal` events; the client folds them, and the instance keeps a bounded signal log for hello/status replay. Prompt answers arrive over the WebSocket or the REST twin `POST /v1/init/sessions/{id}/input`, and an init-tier `GET /v1/models` shares the session-tier discovery (`src/api/routes/providers.rs`) through the fresh-from-disk config read in `src/api/core.rs`.

### Config, state, and secrets

- Config: load, validate, import, export, and canonicalize TOML.
- State: SQLite migrations and repositories for durable runtime records.
- State handle: the daemon's single writer thread, which group-commits queued write jobs with one savepoint per job and publishes their live events after the commit, plus a pool of read-only connections and a WAL checkpointer thread (`src/state/handle.rs`). CLI commands open the store directly.
- Secrets: age-compatible key management and encrypted values.

### Agent runtime

- Agent supervisor: process lifecycle for each configured ACP agent target, plus a per-agent background sync of its ACP session list into local state.
- Array: multi-target fleet with per-target supervision and one primary target as the default and coordination point.
- ACP bridge: ACP initialization, sessions, prompts, updates, and permissions. The adapter's stderr is read into the redacted daemon log and a bounded tail (`src/runtime/agent/acp_bridge/agent_stderr.rs`).
- ACP terminals: client-side `terminal/*` handlers with per-terminal owning tasks, capped output buffers, and command-log recording (`src/runtime/agent/acp_terminal.rs`).
- Session changes: bounded process-local reduction of explicit ACP diff tool content.
- State sweeper: background flips of stalled prompts to terminal `stalled` and idle `active` sessions to `available`, and pruning of expired deleted-session tombstones (`src/runtime/agent/sweeper.rs`).
- Config options: generic ACP session config-option projection and per-session snapshot (`src/runtime/agent/config_options.rs`).
- Permissions: durable approval, denial, cancellation, and expiry.

### Providers and models

- Provider CLI: target activation and status, credential catalog mutation, legacy credential migration, and shared provider validation.
- Model catalog: cached `models.dev` model metadata for prompt modality gating.
- Provider model catalog: live provider model-list fetch and per-provider cache (`src/runtime/agent/provider_model_catalog.rs`) backing `GET /v1/models` and `availableModels` provisioning, plus the endpoint probe the server's Pi Agent starts run for a provider row with several endpoints and the hidden-endpoint reader Pi's launch env uses.
- Agent switch: harness migration planning, provider/API-key compatibility, model selection on the switch route (`src/api/routes/agent/switch/model.rs`), and the pending-switch journal (`src/runtime/agent/switch_journal.rs`) that makes retries converge.
- Native config import: redacted inspection and transactional semantic replacement of supported harness global config.
- Launch-env overlay: the client-set variables every agent adapter spawn takes, persisted in the runtime home, validated against the other spawn sources, and carried by every launch-env push (`src/runtime/agent/launch_env_overlay.rs`).
- Native session files: each harness's session store location, cwd directory naming, and header validation for exporting and importing one agent session file (`src/runtime/agent/native_sessions.rs`).

### Install and update

- Install catalogs: curated agent registry.
- Agent Skills: configured and ad-hoc GitHub source resolution and the skills installer (init plus day-2 `acps skills` / `/v1/agent/skills`).
- Agent updates: managed-agent update orchestration and installed-vs-upstream version checks (`src/runtime/install/agent_updater.rs`, `agent_version_check.rs`).
- Install ownership: whether each binary an agent install lays down, resolved the way spawning resolves it, is one acp-stack installed or an operator kept, read from the path and sha256 installer runs record (`src/runtime/install/install_ownership.rs`).
- Dependencies: declaration checks, explicit install actions, tracked apply runs, and detached init workers.
- Managed Node runtime: installs and keeps the Node.js major that agents, installers, and dependency shells resolve first on the managed `PATH` (`src/runtime/node_runtime.rs`, `process_runner::managed_path_dirs`).
- Net rate limit: process-wide per-domain pacing and rate-limit circuit for outbound HTTP to quota-bearing hosts (`src/runtime/net_rate_limit.rs`).

### Workspace and isolation

- Workspace: bounded file operations and workspace source materialization.
- Workload filesystem: no-follow file operations below a trusted anchor, run with the process credentials or on a dedicated thread holding the workload identity's filesystem credentials, plus staged-tree handoff and workload access checks (`src/workload_fs.rs`).
- Command gateway: policy-mediated shell command execution and output capture.
- Sandbox: optional isolation backend wrapping each harness and mediated-shell spawn, masking the daemon's secrets, state, and socket. The workload identity resolves into a `SandboxProfile` that every wrapped spawn carries (`src/runtime/sandbox/identity.rs`), and `off`-mode spawns under an identity run in per-spawn cgroups (`src/runtime/sandbox/cgroup.rs`).
- Host exec: the runtime-owned cwd, environment, and identity-safe `PATH` Agent installs, updates, and their probes run with (`process_runner::HostExec`).
- Extensions: typed, data-declared integration seams (`src/extensions.rs`), namely the network-provider policy the sandbox consumes and the managed-state apply orchestration.

### Observability and edge

- Logging: local event history, metrics, and optional external sink.
- Redaction: a process-wide registry of secret values the secret store decrypts, plus one shared credential-shape list, applied to text that is persisted, returned, or logged (`src/redaction.rs`).
- ACP trace: the opt-in `[logging].acp_trace` tap on each agent connection's line transport, logging every JSON-RPC frame redacted and bounded (`src/runtime/agent/acp_trace.rs`).
- Edge: reverse-proxy/tunnel artifacts and optional Cloudflare provisioning.

### Dev-only

- HTTP client: single outbound-client constructor (`src/http_client.rs`); `test-fixtures` builds route every non-loopback request to a dead loopback proxy, and `fs_util::home_dir` refuses a HOME outside the temp dir, unless `ACP_STACK_TEST_DISPOSABLE_HOST=1` marks the host as throwaway (docker test image, CI).
- Schema export: `dev-tools`-only (`src/schema_export.rs`); derives the published `/v1` JSON Schema from the wire DTOs with a coverage check, regenerated via the `generate-api-schema` bin.

## Boundaries

### Data

- Config is portable and contains references, never secret values.
- SQLite is the local source of truth for runtime history.
- The secret store is the only source for secret values.
- External telemetry sinks consume the same normalized event stream as local SQLite logging.

### Agent

- `acp-stack` supervises one or more agent targets per runtime; Array mode adds targets beyond the single default, with one `primary_target` as the coordination point (see [../specs/array.md](../specs/array.md)).
- Agent behavior stays behind ACP; `acp-stack` owns runtime mediation around it.
- Native Agent-config import derives the parser and fixed user-global destination from the configured harness, separates compatible canonical candidates from protected and unmanaged fields, and commits canonical and harness-native files as one journaled transaction.

### Isolation and extensions

- The sandbox backend is selected by config and is portable across deployments; the masked sensitive paths are derived from the runtime's own path helpers, never from operator config.
- With a workload identity, the runtime home (installs, managed `PATH`, masks, config, state) and the workload home (child `HOME`, native Agent config, skills) are separate, and runtime code takes both explicitly.
- Platform-specific behavior ships behind the typed extension seams (`[extensions]`), each a generic contract `acp-stack` supervises or serves without learning the extension's semantics. Routes stay static, and plugin code runs only in external processes (see [../specs/extensions.md](../specs/extensions.md)).
- Network isolation is the `network-provider` extension type on the `unshare` backend: a per-spawn supervisor owns the namespace lifecycle and gates workload execution on the provider's setup. All network policy lives in the provider behind a small versioned env-var contract.
- Managed state is the `managed-state` extension type: an external orchestrator owns a named namespace through one fixed admin apply endpoint with revision watermarks, and the secret store enforces operator-vs-external provenance. A `provider-credential` namespace holds one provider credential; a `secret-environment` namespace holds env var names mapped to secret refs, which the agent and command spawn seams (`acp_bridge/spawn.rs`, `mediation/commands/exec.rs`) resolve at every spawn. During hosted init the same apply runs through the init-tier `POST /v1/init/credential`, which commits flat-store secrets and the apply under one lock.

### Surfaces and deployment

- `acps init serve` exposes bootstrap init routes plus an init-tier `GET /v1/models`, and exits after result acknowledgement. The server and the init wizard share one secret-store handle, so whole-file persists from the credential deposit route and the wizard never interleave.
- The local socket is allowlisted for low-risk observability plus admin-enabled session-tier HTTP access; public admin APIs stay off it.
- Deployment profiles change only process and edge shape, never runtime behavior.

## Maintainer Notes

Development and verification guidance lives in [development.md](development.md). Product behavior contracts live under [../specs](../specs).

After changing any `/v1` request/response DTO or the config schema, regenerate the published schema with `cargo run --features dev-tools --bin generate-api-schema` and commit the updated `docs/specs/api/acps-schema.json` + `.meta.json`. The `--all-features` test run byte-compares the checked-in files and verifies coverage of the handler surface, so an un-regenerated change fails CI and blocks tagging. A new endpoint whose payload types are not registered in the `src/schema_export/{requests,responses}.rs` umbrellas fails the coverage test.
