# Security

`acp-stack` treats local instance integrity as part of the product contract. The runtime fails fast on unsafe config and keeps secret values out of config, responses, and logs.

## API Keys

Two API keys are generated on first init:

| Key     | Scope                                                                   |
| ------- | ----------------------------------------------------------------------- |
| Session | public session-tier API calls, including session lifecycle and prompts  |
| Admin   | secrets, config import, agent process control, and sensitive operations |

The session key can be regenerated. The admin key is generated once and is replaced only by resetting and reinitializing the instance.

Plaintext auth keys are printed only at init or session-key regeneration time. Local state stores one-way verifier rows for the session and admin keys. Auth keys stay out of config and `secrets.age`.

`acps init serve` uses a separate bootstrap bearer token supplied by environment variable or file. The token stays out of persisted state and is valid only for the bootstrap init routes.

Hosted init status, event replay, and the category state surface keep plaintext auth keys and secret values out. That surface covers `signal` events and the replay embedded in `hello` and status. A settled category reports ids and secret ref names only. Keys appear only in the explicit WebSocket result handoff and are cleared from memory after `ack_result`.

## Key Tiering

Tiering is strict: admin and session keys grant disjoint route sets. The admin key is rejected on session-tier routes with `401 auth.wrong_kind`. The session key is rejected on admin-tier routes with the same code.

Session-tier routes cover the public API operations outside management and destructive actions: config export, workspace operations, command runs, session and prompt lifecycle, and permission approve/deny. Session operations stay session-tier even when they write rows.

`[local].session_auth = "keyless"` is a local Unix-socket exception; public API tiers stay unchanged. When enabled, same-user local callers reach session-tier HTTP routes through `acps` on socket ownership alone. Public HTTP routes still require the session key and still reject the admin key.

Both keys are presented as `Authorization: Bearer <key>` and validated against stored verifiers in constant time.

## Secret Store

Secret values are stored in the encrypted local secret store. Config files carry secret reference names only.

The same `secrets.age` ciphertext contains the instance-wide provider credential catalog. It covers mapped providers, keyed by their canonical env vars, and configured custom providers, keyed by the provider's configured `api_key_ref`. Config validation requires the `api_key_ref` to be identical across every declaration of that custom provider id, since one credential set is stored per id.

A provider has either one aliasless credential or a permanently promoted alias map. Each credential bundle contains its required and supplied env fields and retained source-ref names. An opaque revision on each bundle serves only to detect whether a running process is stale.

Catalog entries carry a provenance source: operator (the default, written by CLI and import flows) or external, owned by a named managed-state extension namespace (see [extensions.md](extensions.md)).

Overwrite protection is a property of the store. Operator flows refuse to touch external entries. An external namespace can only create entries or replace its own. The ciphertext also carries each namespace's applied-revision watermark, persisted atomically with the catalog swap. This keeps the watermark aligned with the stored credential.

### Rules

- Secret values stay out of API responses.
- Credential values and revisions stay out of provider status and credential-list output.
- Config export returns refs only.
- Agent and MCP secrets are injected only where explicitly referenced.
- Secret-ref fields reject likely pasted secret values.
- Auth keys live outside the secret store.

## HTTP Hardening

The public API enforces:

- bearer authentication
- auth tier checks
- CORS and WebSocket Origin allowlists
- request body limits
- per-key and per-IP rate limits
- temporary blocking after repeated auth failures
- bounded trusted-proxy handling
- security event logging

`trust_proxy_headers = true` accepts forwarded client metadata only from exact IPs listed in `trusted_proxies`. Keep broad public ranges out of `trusted_proxies`.

## Auth Failures And Rate Limits

Every rejected authentication is recorded in the `auth_failures` table with a structural `reason` (`missing`, `malformed_header`, `invalid`, `wrong_kind`). The attempted token value stays out of the record. After `auth_failures_per_minute` rejections in a 60-second window, the client IP is blocked for `auth_block_duration`.

Hardening errors use stable codes in the standard error envelope:

| Status | Code                                 | Trigger                                                          |
| ------ | ------------------------------------ | ---------------------------------------------------------------- |
| `401`  | `auth.wrong_kind`                    | key valid but used on the wrong tier                             |
| `429`  | `auth.rate_limited`                  | per-IP, per-key, or unauthenticated bucket empty                 |
| `403`  | `auth.origin_not_allowed`            | CORS / WebSocket Origin not in allowlist                         |
| `403`  | `auth.local_session_access_disabled` | session-tier route on the local socket with keyless access off   |
| `413`  | `request.too_large`                  | request body exceeds the configured cap                          |

## Permissions

Permission policy applies to ACP permission requests and mediated shell commands.

| Policy input      | Behavior                                   |
| ----------------- | ------------------------------------------ |
| `deny` match      | reject immediately                         |
| `review` match    | create a permission request or audit event |
| `auto` mode       | allow unmatched requests                   |
| `supervised` mode | require approval for unmatched risky work  |
| `locked` mode     | require approval for unmatched commands    |

Shell command policy matches both raw and shell-word-normalized command forms. Constructed command words require review when no deny or review pattern matches.

Pending requests expire according to config. Approval and denial decisions are durable events.

### ACP client terminals

`terminal/create` executes directly: the VM is the security boundary in place of a permission-service gate. Agents send `session/request_permission` separately when their own policy requires review.

#### Compensating Controls

- Every terminal is recorded as an `acp`-origin row in the durable command log with its output and exit status.
- Terminal children inherit the same `[workspace.sandbox]` profile as the agent harness.
- Their working directory is confined to the session workspace.
- They receive a clean session environment: managed `PATH` and `HOME`, the agent-supplied vars, and a managed `secret-environment` namespace's entries ([extensions.md](extensions.md#capability-secret-environment)).
- The `[agent].env` provider secrets go only to the agent process itself.

## Workspace Boundary

Workspace paths are resolved under `[workspace].root`. The one absolute path API callers may send is a download's, which requires a workload identity and opens the file with the identity's credentials. In every sandbox mode, a download that resolves to a masked file or into a masked directory returns `404 workspace.not_found`, as a missing file does. The runtime rejects other absolute paths from API callers, `..` traversal, embedded NUL bytes, reads and writes above `workspace.max_file_bytes`, and uploads above `workspace.max_upload_bytes`. Oversized ones return `413 workspace.too_large`.

Workspace reads, writes, uploads, and deletes follow symlinks and hard links like the kernel does, and refuse a path whose resolved form leaves the root with `400 workspace.symlink_escape`. A write through a symlink replaces the file at the end of its chain and keeps the link; a delete of a symlink removes the link. Writes replace the target atomically, and a non-regular target is refused. An upload creates a new entry under a free name with a no-replace rename, so it never replaces or writes through an existing entry.

With `[workspace.sandbox].workload_user` set, every operation runs with the identity's filesystem credentials, so the kernel decides what a link reaches. A link to a path the identity cannot open fails with `403 workspace.permission_denied`, and a write through a link to a file owned by another user fails with `400 workspace.path_invalid`. Either way the target is unchanged.

ACP `fs/read_text_file` and `fs/write_text_file` requests carry absolute paths by protocol. The runtime accepts them only when they resolve inside the session workspace through the same walk. Each write records a durable `fs.write` audit event.

## Local Interface

Keyless local `acps` views use a local Unix socket protected by filesystem permissions. Low-risk observability routes are always open on the socket, gated by filesystem permissions rather than public session or admin API keys.

When `[local].session_auth = "keyless"` is enabled by an admin, same-user local callers can also reach session-tier HTTP routes on socket ownership alone. Admin-tier operations stay off the local socket. Reading secret values, rotating keys, importing config, applying dependencies, and controlling public WebSocket disconnections all require the public admin API.

## Native Config Import

Native Agent-config inspection and mutation are admin-tier operations. Inspection manifests contain paths and classifications only; field values, commands, headers, credentials, and login state stay out. Uploaded content is capped at 1 MiB; the raw document exists only in the process-local, revision-bound inspection draft.

A selected import durably stages only the prepared canonical config and stripped native residual. Hosted init keeps the raw document out of persisted init arguments, events, progress, and handoff metadata.

Credentials, authentication state, permission and sandbox controls, and other `acps`-owned security fields are removed before an unmanaged residual can be written. Unmanaged hooks, notification commands, command helpers, plugins, or formatters require explicit acknowledgement for the inspected SHA-256 revision.

Native transaction targets are fixed under the workload home, which is the runtime user's home when no workload identity is declared. Symlinks along the path and at the target are followed, and the directories and file they resolve to must be owned by the workload user, with a regular file at the target. Without a workload identity, managed directories and files use owner-only permissions.

## Deployment Posture

Production deployments should:

- run as an unprivileged runtime user
- configure `[workspace].runtime_user` to a local user that resolves on the host
- keep config and state directories owner-only
- bind the daemon to loopback unless a trusted platform requires otherwise
- terminate TLS at a reverse proxy or Cloudflare Tunnel
- keep runtime auth and origin checks enabled behind the edge

Dependency apply is the one path that escalates privilege: only for `scope = "system"` install actions, only through passwordless `sudo -n` (never a password prompt or a tty), and only for operator-declared snippets the operator confirmed.

## Sandbox

By default the agent harness and mediated shells run in the same process tree and OS user as the daemon, which holds the runtime's secrets, config, and control socket. For an untrusted workload this means in-runtime policy is bypassable and the on-disk secrets are directly readable.

`[workspace.sandbox]` wraps every harness and mediated-shell spawn in an isolation backend so the workload cannot read the daemon's sensitive paths or reach its socket. The default is `off`, which preserves single-process behavior unchanged.

The masked set is always derived from the runtime's own path helpers, covering the config directory (`~/.config/acp-stack`, holding config and the age key) and the state directory (`~/.local/share/acp-stack`, holding the secret store, state database, and local socket), so an operator cannot misconfigure the protection away. `[workspace.sandbox].mask_paths` only adds to that set.

Masking comes in two keys, matched to the filesystem object being hidden. `mask_paths` takes directories and covers each with an empty `tmpfs`. `mask_files` takes non-directory paths, a unix socket or a plain file, and binds an empty read-only regular file over each. `mask_files` is an `unshare` feature: config validation rejects a non-empty `mask_files` under `bwrap` or `custom`, and `off` skips every mask. Both take absolute paths. A symlink entry masks the path it resolves to, so access through the link still lands on the mask.

Backends are selected by `[workspace.sandbox].mode`:

- `off` runs the command verbatim. With a workload identity declared it adds only the privilege drop described under Workload Identity.
- `unshare` runs the workload in fresh mount, pid, ipc, and uts namespaces with a private `/proc`, the sensitive directories masked with `tmpfs` and every declared `mask_files` entry masked with an empty read-only file, then all capabilities and `no_new_privs` dropped before exec. Requires the daemon to hold `CAP_SYS_ADMIN`, as in a privileged container.
- `bwrap` applies the same directory masking through `bubblewrap`, for hosts with unprivileged user namespaces.
- `custom` takes an operator-supplied wrapper argv in `[workspace.sandbox].wrapper`, for any other mechanism such as `systemd-run` or `firejail`.

Secrets referenced in `[agent].env` are still delivered to the harness through its environment under every backend; only on-disk secrets and the control socket are masked. The same wrapping applies to mediated shell commands, so a shell command the agent runs cannot read the daemon's secrets either.

### Workload Identity

`[workspace.sandbox].workload_user` names a local user the agent harness, ACP terminals, and mediated commands run as, so the workload cannot rewrite anything the runtime owns. It resolves at load to a uid, gid, and home. `unshare` and `off` honor it.

```toml
[workspace.sandbox]
mode = "unshare"
workload_user = "agent"
```

`serve` refuses to start with a named error when the declaration cannot hold:

- `sandbox.workload_user_unresolved`: the user does not exist.
- `sandbox.workload_user_lookup_failed`: the passwd lookup itself failed.
- `sandbox.workload_user_is_root`: the user is uid 0.
- `sandbox.workload_user_is_runtime`: the user is the runtime's own uid.
- `sandbox.workload_user_shares_group`: the user's primary gid is 0 or the runtime's own gid.
- `sandbox.workload_user_mode_unsupported`: the mode is `bwrap` or `custom`.
- `serve.sandbox_failed`: a host prerequisite below is missing.

The workload process:

- Runs with the identity's uid and primary gid, no supplementary groups, `no_new_privs`, and empty inheritable, ambient, and bounding capability sets, so its effective and permitted sets are empty.
- Sees the identity's home as `HOME`. Native Agent config and skills live there. Installs, the managed `PATH`, masks, config, and state stay under the runtime home.
- Gets a `PATH` with every directory the identity can write removed. Entries the operator declares in `[workspace.sandbox].workload_path_prepend` are kept, in order, even when the identity can write them. The sandbox chain runs `setpriv`, `unshare`, and `acps` by absolute path, so no privileged helper resolves anything through the workload `PATH`.
- Under `off`, gets the privilege drop with no namespaces and no masks.

Termination does not depend on signalling the identity's uid:

- Under `unshare`, the workload re-arms its parent-death signal after the uid change, so stopping `unshare` tears down the whole pid namespace.
- Under `off`, each spawn runs in its own cgroup under the runtime's cgroup and is stopped with `cgroup.kill`. `serve` kills and removes cgroups a previous run left behind.
- A graceful SIGTERM reaches the workload only when the runtime holds `CAP_KILL`. Otherwise a cancel stops the workload when its grace window ends.

Files the runtime reads or writes for the workload use the identity's filesystem credentials on a dedicated thread: ACP `fs/*` requests, workspace API reads and writes, native Agent config writes and imports, skill installs, and workspace source materialisation. The kernel marks the `acps` process non-dumpable on the first such credential switch.

Results are owned by the identity. New files follow the runtime's umask, and copied workspace sources keep their source permissions. Paths follow links with the identity's credentials, as described under Workspace Boundary. Walks the runtime makes with its own credentials over a tree the identity can write, such as reading a local workspace source, follow no symlink and refuse hard-linked files.

Workspace sources are cloned or downloaded by the runtime into a runtime-owned staging directory and then copied in as the identity, so clone credentials never reach it. A local data source containing a hard-linked file is refused.

`acps` clears its ambient capability set at startup, so every process the runtime starts begins without capabilities. Only the sandbox wrapper chain gets them back, and it drops them before the workload runs.

Agent installs and updates, and the version and interpreter probes they run, execute as the runtime in a runtime-owned empty directory with the runtime `HOME` and a cleared environment. With an identity declared:

- Their `PATH` omits identity-writable directories, and an executable whose symlink chain has an identity-writable hop is refused with `sandbox.workload_writable_executable`. The network-provider executable and every absolute path among its arguments get the same check at startup and in `acps workspace sandbox set`. An argument that does not exist yet is refused when the identity could create it.
- After an install or update, every hop of the Agent's binary chain must be readable and executable by the identity and not writable by it. Otherwise the install fails with `sandbox.workload_unreachable`.

`[agent].command` and `[agent.install].creates` must be absolute paths or bare names.

The integrator provisions:

- The workload user with a primary group of its own, and a workspace it can write.
- A runtime home the workload user can traverse, so installed Agents stay reachable.
- Ambient `CAP_SETUID`, `CAP_SETGID`, and `CAP_SETPCAP` for the runtime, plus `CAP_SYS_ADMIN` under `unshare`. `CAP_KILL` is optional.
- Under `unshare`, util-linux 2.33 or newer for `setpriv --pdeathsig`.
- Under `off`, a cgroup v2 hierarchy on Linux 5.14 or newer with the runtime's cgroup delegated to the runtime user, for example systemd `Delegate=yes`. The packaged systemd unit grants neither ambient capabilities nor delegation.

### Workload Environment

`[workspace.sandbox].workload_env` declares environment variables, and `workload_path_prepend` an ordered list of absolute directories, that every workload spawn starts with. Pre-built tool environments such as a Python venv use it to become the workload's default:

```toml
[workspace.sandbox]
workload_path_prepend = ["/opt/venvs/x/.venv/bin"]

[workspace.sandbox.workload_env]
VIRTUAL_ENV = "/opt/venvs/x/.venv"
```

Both reach the agent process, ACP terminals, and mediated commands in every sandbox mode, and under `workload_user`.

Values are literal strings with no `${...}` secret-reference expansion. Secrets belong in `[agent].env` references.

Precedence, lowest first:

1. The environment the spawn otherwise starts with: the managed `PATH` and `HOME` for the agent and terminals, nothing for mediated commands.
2. `workload_env`.
3. A managed `secret-environment` namespace's entries, each resolved from its secret-store ref at spawn.
4. Per-request env: `[agent].env` and runtime-managed launch variables for the agent, the agent's terminal `env`, and `env` on `POST /v1/commands`.
5. A network-provider `workload_env`.

`workload_path_prepend` goes ahead of the `PATH` the spawn otherwise gets, in declared order:

- The agent and terminals: the managed `PATH`, or the terminal request's own `PATH`.
- Mediated commands: the request's allowlisted `PATH`, otherwise the managed workload `PATH`. With nothing declared, a mediated command runs without `PATH`.

Config load refuses, under `workspace.sandbox.workload_env`:

- More than 16 entries, names outside `[A-Za-z_][A-Za-z0-9_]*` or over 128 bytes, and values that are empty, over 16 KiB, or contain NUL.
- `PATH` (use `workload_path_prepend`), `HOME`, any `ACPS_*` name, and the runtime-managed launch variables `KIMI_MODEL_*`, `PI_ACP_PI_BIN`, `PI_ACP_HIDE_PROVIDERS` and `PI_ACP_PROVIDER_MODELS`.
- A name any target's `[agent].env` lists, or a network-provider `workload_env` declares.

The Hermes Agent base-URL variable depends on the selected provider and is settled at spawn: when the runtime sets it to reach a provider's host, the runtime value replaces a declared one.

Config load refuses, under `workspace.sandbox.workload_path_prepend`, more than 16 entries and any entry that is relative, over 16 KiB, or contains `:` or NUL.

### Network isolation (`unshare` only)

Per-spawn network-namespace isolation is declared through a `network-provider` extension instance. Declaration rules and fields, covering the one-instance limit, the unshare requirement, and TOML-only configuration, are specified in [extensions.md](extensions.md) under Type `network-provider`. The constraints that shape the security model:

- No declared instance means host networking: the workload shares the host network stack and the wrapper is unchanged byte for byte.
- `[workspace.sandbox].require_network_provider = true` makes a missing instance fail the spawn with `sandbox.network_provider_required` instead. Config load rejects the key under any mode other than `unshare`.
- A declared instance with a backend other than `unshare` is rejected at config load. In particular `bwrap` network isolation is not implemented, and configuring it would imply an unenforced guarantee.
- Isolated networking requires working Linux `pidfd_open` and `pidfd_send_signal` syscalls. Startup fails closed when the kernel or seccomp policy blocks them.
- `acps workspace sandbox set` refuses, without writing, a mode change that would conflict with a declared network-provider extension.

```toml
[workspace.sandbox]
mode = "unshare"

[extensions.egress]
type = "network-provider"
provider = ["/usr/local/libexec/acps-network-provider", "--config", "/etc/provider.toml"]
provider_timeout = "30s"
provider_stderr = "daemon"
```

Declaring the instance gives every wrapped spawn (agent harness and each mediated command alike) its own fresh network namespace. With an empty `provider` the namespace is deny-all: acp-stack configures nothing, not even loopback. All network policy, including veth devices, routes, DNS, gateways, and proxies, belongs to the operator-supplied provider. acp-stack never injects proxy variables, configures interfaces, resolves DNS, or inspects traffic.

#### Provider Contract

- The provider is invoked as `<executable> setup <configured-args...>` once the namespace exists, before the workload runs. It is invoked as `<executable> teardown <configured-args...>` after the workload exits. Each phase is bounded independently by `provider_timeout` (default `30s`).
- The executable must be an absolute path. Mediated spawns can run without `PATH` in their environment, so name resolution is not deterministic.
- Setup is fail-closed. On nonzero exit or timeout the workload never runs, teardown is attempted for partial-setup cleanup, and the spawn fails.
- Both phases must be idempotent.
- Each phase runs in an internal monitor's process group. A liveness fd makes supervisor death kill the monitor, provider, and descendants. Providers must stay in that inherited group: no daemonizing, no `setsid`, no detaching.
- The provider runs with the supervisor's privileges, `/` as its working directory (never the agent-writable workload cwd), and a cleared environment holding exactly the contract variables. It must set its own `PATH`. Agent environment variables and secrets never reach it.

The cleared environment carries exactly these variables:

- `ACPS_SANDBOX_NETWORK_PROTOCOL=1` carries the provider protocol version.
- `ACPS_SANDBOX_NETWORK_ID=<random-id>` is a unique identifier for this wrapped spawn.
- `ACPS_SANDBOX_NETWORK_NAMESPACE=<proc-fd-path>` is a namespace handle usable with `setns` or `nsenter`, valid through teardown.
- `ACPS_SANDBOX_NETWORK_PID=<host-pid>` is the namespace-owning process PID, guaranteed during setup only; omitted at teardown.

Provider stdout is always discarded so it cannot corrupt the ACP transport. Provider stderr goes to the daemon's diagnostic channel (`provider_stderr = "daemon"`, the default) or is discarded (`"null"`). It is never attached to a mediated command's captured output. A provider killed by supervisor SIGKILL must reconcile any host resources not tied to namespace destruction on its next run.

A network namespace isolates the IPv4/IPv6 stacks and abstract-namespace Unix sockets. A pathname Unix socket is a filesystem object, so path masking is what hides it: the daemon's own control socket sits inside the tmpfs-masked state directory, and a socket outside the masked directories is declared in `mask_files`.

```mermaid
flowchart TB
    subgraph Daemon["Daemon (trusted, holds privilege)"]
        Sensitive["age key · secret store · config · control socket"]
        Wrap["sandbox::wrap per spawn"]
    end
    subgraph Workload["Workload (untrusted)"]
        Harness["agent harness / mediated shell"]
    end
    Wrap -->|"new namespaces · tmpfs-mask sensitive paths · drop caps · no_new_privs"| Harness
    Harness -. cannot read .-> Sensitive
```

## Security Self-Check

The admin-tier public `GET /v1/security/check` route and keyless local `acps security check` diagnostic report findings for common misconfiguration: unsafe binds, wildcard browser origins, excessive auth failures, loose file modes, ownership mismatches, unwritable workspaces, unavailable required dependencies, and external logging delivery failures.

Findings include severity (`warning` or `critical`), code, message, an optional structured `details` payload for findings with machine-readable context, and remediation when an operator action is available.

### History

Every self-check invocation through `GET /v1/security/check` is persisted into the `security_runs` and `security_findings` tables in the local state database. The check response includes the generated `run_id` so operators can correlate the live response with the durable row. Runs are kept indefinitely.

- `GET /v1/security/history?limit=N&after=<run-id>` (admin tier) returns recent runs newest-first with aggregate counts and a `next_cursor` for keyset pagination while a full page is returned. The cursor is `null` once a short page comes back (an exactly-full final page still yields a cursor whose follow-up returns no rows). `limit` defaults to 20 and is capped at 500 (values above it are clamped, not rejected).
- `GET /v1/security/history/{run_id}` (admin tier) returns a single run with its findings in emit order, replaying exactly what `acps security check` produced.
- `acps security history [--limit N] [--after <id>] [--json]` prints the operator table or raw JSON.
- `acps security show <run-id> [--json]` prints the run summary plus its findings.

Aggregate run status is `succeeded` when no critical findings were emitted and `failed` otherwise; the orthogonal `ok` boolean is true only when neither warnings nor critical findings were emitted.

### Finding categories and remediation coverage

Every newly emitted finding carries a non-empty remediation; findings replayed from history written before this guarantee may lack one. The category-to-code map for the operator-facing self-check is:

- key: `auth.failure_threshold`
- file permission: `runtime.path_ownership`, `runtime.path_mode_loose`, `runtime.path_uninspectable`, `runtime.workspace_not_writable`
- origin and CORS: `http.wildcard_origin_public_bind`, `edge.cloudflare.unsafe_origins`
- proxy: `http.trust_proxy_without_trusted_proxies`, `edge.cloudflare.missing_local_trusted_proxies`
- sink: `logging.supabase.delivery_failing`
- deps: `deps.required_unavailable`
- runtime user: `runtime.user_mismatch`
- bind: `api.public_bind`, `edge.cloudflare.public_bind_tunnel`, `edge.cloudflare.cloudflared_missing`, `edge.cloudflare.headers_missing`, `edge.cloudflare.direct_public_requests`

`deps.required_unavailable` is emitted when required dependency declarations are unavailable. Details include a bounded list of dependency names, kinds, features, and reasons; the complete report remains available from `acps deps check`.
