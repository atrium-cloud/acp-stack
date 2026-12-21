# Endpoint Reference

All public HTTP routes are versioned under `/v1`. Clients authenticate with a bearer key:

```http
Authorization: Bearer <key>
```

The tier names (`init`, `session`, `admin`, `local`), the response envelope, and the error-code model are defined in [api.md](api.md). Each entry below uses the same fields:

- Tier names which key authorizes the route.
- Request gives query parameters and body shape.
- Response gives the `data` payload of the success envelope.
- Errors lists route-specific typed error codes.
- Notes records behavioral contract facts.

## Local Socket Exposure

The local Unix-socket router always serves selected low-risk daemon-backed routes keylessly for local `acps` commands:

- `GET /v1/sessions`
- `GET /v1/sessions/-/status`
- metrics summary
- WebSocket summaries
- the security diagnostic

Session-tier HTTP routes are also mounted on the local socket and serve only while `[local].session_auth = "keyless"` is active, returning `403 auth.local_session_access_disabled` otherwise. The local socket omits admin-tier routes, auth rotation, config import, secret mutation, dependency apply, WebSocket disconnects, and WebSocket upgrades.

## Bootstrap Init

`acps init serve` exposes the routes in this section plus the session-tier `GET /v1/models` (below), served here on the `init` tier; this mode omits the other normal session/admin `/v1` routes. Calls use exactly one `Authorization: Bearer <bootstrap-token>` header; the token comes from process input alone.

### `POST /v1/init/sessions`

- Tier: `init`
- Request: starts one active init session. Accepts optional initial agent/provider/model/workspace args, environment configuration declarations, and an in-memory native config upload. Unknown request fields are rejected. Body fields, grouped:
    - Agent/provider/model/mode/effort: `agent`, `provider`, `api_key_ref`, `model`, `mode`, `effort`, `custom_provider`, `provider_name`, `base_url`, `provider_api`, `model_name`, `context`, `output_max_tokens`, `skip_testflight`, `testflight`, `native_config` (`{ "filename", "content" }`).
        - `mode` is the initial session mode id, validated against the agent's ACP-advertised `mode` values by the same provisional session that discovers models. Declaring it skips the streamed mode picker.
        - `effort` is the initial reasoning-effort value, validated the same way against the agent's advertised `thought_level` values. Declaring it skips the streamed effort picker.
        - `api_key_ref` and `custom_provider` each require `provider`. `provider_name`, `base_url`, `provider_api`, `model_name`, `context`, and `output_max_tokens` each require `custom_provider: true`.
    - Custom agent (the escape-hatch agent, mirroring the `--custom-agent-*` flags): `custom_agent_id`, `custom_agent_name`, `custom_agent_command`, `custom_agent_args` (array), `custom_agent_install`, `custom_agent_creates`.
        - Custom-agent prompts are never streamed, so the whole spec must arrive here.
        - Every other field in this group requires `custom_agent_id`.
        - `custom_agent_id` requires non-blank `custom_agent_command` and `custom_agent_install`, and conflicts with `agent`, `provider`, `model`, `mode`, `effort`, and `custom_provider: true`.
        - Reserved and registry-colliding ids are rejected later, in-session, where the registry is in hand.
    - Run selection: `resume` and `fresh` booleans, matching `--resume` and `--fresh`; they conflict with each other.
        - `resume` continues the most recent unfinished or failed run instead of starting another. Recorded arguments replay, and any field set in this request layers on top like an explicit flag.
        - Hosted init rotates keys on every run, including a resumed one.
    - Workspace: `workspace_root`, `workspace_uploads`, `runtime_user`, `sandbox`, `code_from` (array of git URLs), `data_from` (array of local paths or https archive URLs).
    - Environment configuration (mirrors the `acps init` flag and wizard surface). These replace the interactive environment wizard, which is never streamed to hosted clients. The one exception is the post-install MCP step, whose prompts stream when this request declared no MCP server.
        - `mcp_preset`: array of preset ids (`linear`).
        - `mcp_stdio`: array of `{ "name", "command", "args": [...], "env": [...] }`. Each `env` entry is a bare secret ref name exported into the server's environment, or a `VAR=template` entry whose template interpolates `${SECRET_REF}` (rules in [config.md](../config.md)).
        - `mcp_http`: array of `{ "name", "url", "headers": [{ "name", "value_ref"?, "value"? }] }`. Each header sets exactly one of `value_ref` (whole-value secret ref) or `value` (a `${SECRET_REF}`-interpolated template). URLs must be https, or http to a loopback host (a local relay endpoint).
        - `skills_source` + `skills`: explicit skill selection, same semantics as `--skills-source`/`--skills`; both must be declared together. An unsatisfiable skills declaration (e.g. the selected agent has no Agent Skills install directory) fails the init session.
        - `deps` and `deps_system`: arrays of `{ "name", "shell" }` install records (user/system scope). `deps_apply` + `deps_apply_yes`: booleans, must be set together (the interactive apply confirmation is never streamed). When set, init runs the declared install actions; otherwise dependencies are declared in config but not installed. `deps_apply_async` requires `deps_apply` and makes the dependency step report disposition `background`. `standard_agent_work_deps` and `browser_use`: booleans enabling the standard dependency bundle and the browser-use profile.
        - `data_sources`: array of tagged records, each with an optional `name`. The tagged shapes are `{ "type": "local", "path" }`, `{ "type": "https", "url", "expected_sha256"?, "max_download_bytes"?, "max_extracted_bytes"? }`, and `{ "type": "s3", "bucket", "region", "prefix"?, "access_key_ref", "secret_key_ref" }`.
    - Extensions: `extensions`, a map of extension name to declaration table, e.g. `{ "network-egress": { "type": "network-provider", "provider": [...] } }`.
        - Declarations stage into a freshly-created starter config before any tracked step runs, so a network-provider declaration routes every sandboxed init phase through the egress provider from the start.
        - Applies only when creating a starter config; a request carrying `extensions` against an existing config is rejected on the start request itself (see the `400` starter-only error below). The exception is `resume`: a resumed run keeps the recorded run's original staging, and re-declared `extensions` are ignored, matching `data_sources` and `deps`.
        - Semantic validation (name shape, per-type field discipline, the network-provider/unshare pairing) runs in-session with the rest of config validation, matching the deferred-validation note below.
        - `sandbox_mask_paths`: array of absolute paths unioned into the starter config's `[workspace.sandbox].mask_paths`. A network-provider declared here needs its egress config and state dirs masked from the first sandboxed spawn, so the caller declares them alongside. Entries must be non-blank absolute paths, validated in-session like the extension declarations; duplicates collapse. Applies only when creating a starter config, with the same rejection discipline as `extensions`.
        - `sandbox_mask_files`: array of absolute non-directory paths unioned into the starter config's `[workspace.sandbox].mask_files`, masked with an empty read-only file rather than a tmpfs, for a host control socket or a plain file the sandboxed agent must not reach. Same entry rules, duplicate collapse, and starter-config-only discipline as `sandbox_mask_paths`.
        - `sandbox_workload_user`: the starter config's `[workspace.sandbox].workload_user`, the local user every sandboxed spawn runs as (see [security.md](../security.md#workload-identity)). Validated in-session; starter-config-only like `extensions`.
        - `sandbox_require_network_provider` (boolean, default `false`): the starter config's `[workspace.sandbox].require_network_provider`. Validated in-session; starter-config-only like `extensions`.
        - `sandbox_workload_path_prepend` (string array, default empty): the starter config's `[workspace.sandbox].workload_path_prepend`. Validated in-session by the config schema's rules; starter-config-only like `extensions`.
        - `sandbox_workload_env` (string map, default empty): the starter config's `[workspace.sandbox.workload_env]`. Validated in-session by the config schema's rules; starter-config-only like `extensions`.
        - `local_session_auth` (`keyless` | `session-key`, default unset): the starter config's `[local].session_auth`; unset keeps the schema default `session-key`. Starter-config-only like `extensions`.
    - Update policies (mirror the `--stack-update`/`--agent-update` flags; declared up-front, never streamed):
        - `stack_update` (`on` | `security` | `off`) with optional `stack_update_frequency` (day/week units, e.g. `1d`, `3w`).
        - `agent_update` (`on` | `off`) with optional `agent_update_frequency` (hour/day/week units, e.g. `12h`, `1d`).
        - Each `*_frequency` requires its policy. Omitted policies leave the config schema defaults intact.
        - `agent_update` is honored only for managed registry agents. `agent_update: "on"` against a custom agent fails the session.
    - Agent CLI version and existing installs (mirror the `--agent-version`/`--existing-agent` flags; declared up-front, never streamed):
        - `agent_version`: the agent CLI version to install instead of its latest release. A GitHub install fetches it as its release tag as written, then with one leading `v` added or dropped when that tag has no release; an npm install uses it as the package version with one leading `v` dropped when a digit follows it. Letters, digits, `.`, `_`, `+`, and `-`, starting with a letter or digit. A CLI installed only by its vendor's script, bundled inside its adapter, or installed by `[agent.install]` fails the session with `agent.version_unsupported`.
        - `existing_agent` (`use-existing` | `replace-latest` | `replace-version`): what init does with an agent CLI acp-stack did not install. `replace-latest` also clears `[agent].harness_version`. `replace-version` requires `agent_version`; `use-existing` and `replace-latest` conflict with it; each violation is a `400`.
        - Absent `existing_agent` replaces such a CLI with `agent_version` when given, else with the configured `[agent].harness_version`, else with its latest release. An ACP adapter acp-stack did not install is always replaced with its latest release.
    - `defer_provider_credentials` (boolean, default `false`): declares that the caller will push the configured provider's credential through the managed-state extension after init. A missing ref the push can deliver is not prompted and soft-passes, covering a custom provider's api-key ref, or a mapped key-based provider's api-key and companion env vars under the names the agent reads. A ref the push cannot deliver stays required and fails the session: a noncanonical api-key alias, a `VAR=template` inner ref, and an agent-native-auth provider's refs. Without the declaration, a missing provider ref fails the session.
    - `provider_check` (boolean, default `false`): every discovery close runs one real turn with the configured model and reports a `provider_check` signal. The run parks for the close even when no discovery prompt was issued, and a failed check parks it again for the next close. See [init.md](../init.md#provider-check).
    - `provider_check_testflight` (boolean, default `false`): the provider check runs the registry's tool-using testflight prompt with its file check, and the `provider_check` signal carries `agent_test`. Requires `provider_check: true`; otherwise `400 request.invalid_param`.
- Response: `{ "session_id": "...", "status": "running" }` in the standard success envelope. `status` is one of `running`, `waiting_for_input`, `awaiting_discovery_close`, `completed_awaiting_ack`, `errored`, `cancelled`, or `closed`. The same set backs the status route and the cancel route's `{session_id, status}` body.
- Errors:
    - `409 init.session_active` is returned when another session is running or awaiting result acknowledgement. Also returned while a failure is parked (see lifecycle below).
    - `400` is returned when a cross-field rule is violated. The error names the offending field and never echoes its value.
    - `400` is returned for MCP secret-value position violations: env entries and header `value_ref`/`value` carrying pasted-credential shapes (rejected without echoing the value), ref-name or template syntax failures, or headers violating the exactly-one rule.
    - `400` is returned for a `*_frequency` with no matching policy.
    - `400 init.starter_config_only` is returned when a starter-only declaration (`extensions`, `sandbox_mask_paths`, `sandbox_mask_files`, `sandbox_workload_user`, `sandbox_require_network_provider`, `sandbox_workload_path_prepend`, `sandbox_workload_env`, `local_session_auth`, `data_sources`, `data_from`, `deps`, `deps_system`, `standard_agent_work_deps`, or `browser_use`) arrives while a config already exists and `resume` is not set. MCP declarations (`mcp_preset`, `mcp_stdio`, `mcp_http`) against an existing config get the same `400`, with `resume` set or not. `details.field` names the offending field, or the matching `acps init` flag where the field mirrors one. No session is created, so the caller adapts the body and retries without acknowledging an errored session.
- Notes:
    - The route validates request shape, the cross-field rules, and the MCP secret-value positions in full at the boundary. Remaining semantic validation of field values (MCP URL scheme rules, data-source paths, and the enumerated values of `stack_update`, `agent_update`, `sandbox`, and `provider_api`) happens in-session. A declaration invalid only in those ways returns `200` with `"status": "running"` and then fails the init session.
    - Secret values referenced by these declarations (MCP `env`/`value_ref` entries, refs inside `${}` templates, S3 key refs) are never carried in the request body. Init collects any refs missing from the secret store over the prompt stream as `password` inputs with `required: false`.
    - Answering a secret-ref prompt with `null` skips the ref without failing the session. A skipped MCP secret later surfaces through runtime MCP health. A skipped S3 key ref fails workspace materialization.
    - Provider key refs follow the `defer_provider_credentials` rule above. Otherwise their prompts stream `required: true`; a `null` answer is accepted, but a still-unresolved ref fails the session.
    - The values never appear in status or event replay.
    - Environment declarations the installed agent's capabilities do not cover do not fail the session. They are written to config, skipped at runtime, and reported only through the result payload's `ignored_features` (see [init.md](../init.md#platform-handoff-json)), never through `progress` frames.

### `GET /v1/init/sessions/{id}`

- Tier: `init`
- Request: none.
- Response: non-secret status, the `signals` replay, pending input, recent progress, `last_activity_age_secs`, and `completed_awaiting_ack` when a result exists.
    - Pending input entries carry `request_id`, `kind`, `style`, `prompt`, `required`, optional `default`, and per-option `index`, `value`, `label`, and `hint`. A `config_option` input additionally carries the advertised option as `config_option`: stable `id`, `name`, optional `description` and `category`, `type`, `current_value`, and select `options` when applicable.
    - `kind` is the machine-readable prompt identity (`agent`, `provider_id`, `model`, `mode`, `effort`, `mcp_transport`, `secret_ref_value`, and so on) and is the field a client routes on. `style` remains the rendering hint.
    - Option `value` is a stable id that survives display rewording, so answers may address a choice as `{"value": "<id>"}` in addition to the index, label, and `null` forms. An unknown value is rejected as an invalid parameter.
    - A native upload produces `style: "native_config_review"` plus the redacted `inspection`. Its client response value is the revision-bound selection object used by the normal import contract.
    - `last_activity_age_secs` is the idle time leading up to that request, measured before the request itself counts as activity. It supports backend-side reap decisions.
    - While the discovery phase is open the body carries `discovery`: `{ "state": "open" | "awaiting_close", "revisable": [ { "request_id", "kind", "config_id"? } ] }`. `awaiting_close` means the run is parked on the client's close signal. Each `revisable` entry names one discovery answer that may still be replaced; `config_id` is present on `config_option` entries, which are one lane per advertised option. Option sets are not repeated here: a reconnecting client re-reads them from the init-tier `GET /v1/models` and the recorded `input_required` events. The block is absent before the first discovery answer, after the phase closes, and on a terminal session.
- Errors: none route-specific.
- Notes:
    - Status never includes plaintext session/admin keys or secret input values. The server does not replay keys through status or generic events.
    - On a parked failure, the typed `error` payload is available through this route.

### `GET /v1/init/sessions/{id}/events?after_seq=N`

- Tier: `init`
- Request: `after_seq` query parameter.
- Response: replays non-secret progress, signal, and input lifecycle events. Entries are the same seq-bearing frames a live client receives. Bounded to recent history and may not reach the oldest signals; the authoritative full replay is the `signals` field of the status body and `hello`.
- Errors: none route-specific.

### `POST /v1/init/sessions/{id}/input`

- Tier: `init`
- Request: `{ "request_id": "...", "value": <any>, "deferred": false }`. The REST twin of the WebSocket `input` frame, with the same fields, defaults, and answer semantics, parsed by the same prompt-driver logic. Unknown fields are ignored, matching the frame, so a client may post a socket frame verbatim (including its `type`).
- Response: `{ "request_id": "..." }` in the standard success envelope. The `input_accepted` event still reaches subscribed sockets.
- Errors:
    - `404 init.session_not_found` is returned when no such init session exists.
    - `409 init.input_rejected` is returned when there is no pending input, or a stale `request_id`, including the superseded id of a discovery lane that has since been re-issued. This is the HTTP equivalent of the socket's `init.input_rejected` error frame.
    - `409 init.revision_rejected` is returned for a revision the discovery phase cannot take, because the value is not one the addressed prompt offered, or the phase has already closed. The addressed prompt's previously accepted answer stands. This is the HTTP equivalent of the socket's `init.revision_rejected` error frame.
- Notes:
    - A backend that polls over REST answers prompts here instead of holding a socket open; the two transports are interchangeable.
    - A `request_id` naming an accepted discovery prompt of the open phase is a revision rather than a stale answer. It is validated against the options that prompt offered, acknowledged with the usual `input_accepted`, and applied by the wizard, which re-issues the lanes below it.

### `POST /v1/init/sessions/{id}/discovery/close`

- Tier: `init`
- Request: none.
- Response: the post-close `{session_id, status}`. The echoed status may still read `awaiting_discovery_close` when the wizard thread has not yet woken; the authoritative phase state is the `discovery` event and the status body's `discovery` block.
- Errors:
    - `404 init.session_not_found` is returned when no such init session exists.
    - `409 init.discovery_not_open` is returned when the phase has not opened, has already closed, or a close is already accepted and awaiting the wizard.
    - `409 init.discovery_busy` is returned when the phase is open but not yet parked, because a discovery prompt is pending, a revision is queued, or the wizard is re-probing. Retry once the session reports `awaiting_discovery_close`.
- Notes: the REST twin of the `close_discovery` frame, with the same acceptance rule. An accepted close ends the revisable window at once, before the wizard observes it, so a later revision is refused as `init.revision_rejected` and a second close as `init.discovery_not_open`.

### `GET /v1/init/sessions/{id}/ws`

- Tier: `init`
- Request: WebSocket upgrade.
- Response: the hosted init WebSocket stream.
    - Server frames: `hello`, `progress`, `signal`, `input_required`, `input_accepted`, `discovery`, `result`, `error`.
    - Client frames: `input`, `close_discovery`, `cancel`, `replay_result`, `ack_result`, `replay_error`, `ack_error`.
- Errors: none route-specific.
- Notes:
    - Client `input` frames must include the active `request_id`; stale input is rejected. Unknown fields on a client frame are ignored rather than rejected.
    - The `init.input_rejected` and `init.revision_rejected` error frames carry the refused input's `request_id`, so a client with several answers in flight matches each refusal to its answer: `{ "type": "error", "code", "message", "request_id" }`.
    - For a `config_option` prompt, the input frame's `value` is `{ "config_id": "...", "value": <string|boolean|null> }`. The id and typed value are checked against the advertised option; `null` keeps the agent's current value without writing an override.
    - The discovery phase opens on the first accepted `model`, `mode`, `effort`, or `config_option` answer and spans every later one. A run that issues no discovery prompt never opens the phase and never waits for its close, unless it asked for a provider check.
    - An `input` frame naming an accepted discovery prompt of the open phase revises that answer. The value uses the same grammar as the first answer (index, `{"index"}`, `{"value"}`, label, or `null`; the `{config_id, value}` shape for a `config_option`), and `deferred` is ignored. An accepted revision is acknowledged with `input_accepted`; one the phase cannot take is refused as `init.revision_rejected` and the previously accepted answer stands, including one arriving after a close was accepted but before the wizard observed it.
    - A revision that arrives while the wizard is busy is queued and picked up at its next blocking call. One revision is kept per lane, the latest replacing the earlier, and lanes are drained in the order they were first revised.
    - Revising to `null` clears what the lane wrote: the model, mode, or effort field, or a `config_option` override. The model, mode, and effort lanes re-settle with `category_settled` carrying `value: null`.
    - A revised lane keeps its own `request_id`, so a client holds one stable address per lane. A model revision re-probes the agent and re-issues the mode, effort, and `config_option` prompts with new ids, whose previous ids stop being addressable; it re-probes when the model value changed or the downstream lanes stand withdrawn. Mode, effort, and `config_option` revisions re-issue nothing.
    - A prompt the wizard abandons to service a revision receives no `input_accepted`. The client learns it is gone from the next `input_required` for the same kind.
    - `discovery` is a seq-bearing event carrying `state`. `awaiting_close` announces that the forward pass is done and the run is parked; `closed` follows the close signal. `hello` and the status body carry the same phase under `discovery`, in the shape the status route describes.
    - `close_discovery` carries only its `type`. It ends the revisable window and releases the wizard, and is refused as `init.discovery_not_open` before the phase opens and after it closes, or as `init.discovery_busy` while a prompt is pending, a revision is queued, or the wizard is re-probing. Clients send it once the `discovery` event reports `awaiting_close` or the status reads `awaiting_discovery_close`, and retry a busy refusal. A repeat of an already accepted close is refused as `init.discovery_not_open`.
    - One optional input field is defined: an `input` frame answering the `testflight_confirm` prompt may carry `deferred: true` beside `value: false`. It tells init the answer is a hosting backend that will run the testflight itself after setup rather than an operator declining it.
    - The testflight step then reports `testflight: deferred (runs after setup)` and records the `SkipDeferred` decision instead of `SkipDeclined`. The flag is ignored on every other prompt and on an accepting answer.
    - The final `result` frame carries the platform handoff payload and always includes plaintext `session_key` and `admin_key`. Hosted init generates them on a fresh instance and rotates them over pre-existing state, so every result carries working keys. A successful result's payload also carries the settled agent selection under `selection` (provider, model, mode, and effort, with explicit nulls for lanes that settled without a value).
    - On an `init.ws_lagged` frame the server re-sends `hello`; the client re-folds it and continues.
    - A client must ignore unrecognized signal types, applicability `source` values, and prompt kinds rather than failing, so the stream can gain variants without breaking existing clients.

#### Signal Frames

Each `signal` frame reports one raw fact the wizard observed: a step starting or finishing, a category becoming applicable, settled, or failed, or a provider check verdict. A client renders progress from structure instead of parsing `progress` text.

- Signals are seq-bearing events. They appear in event replay (`after_seq`) alongside `progress`, one event per fact and no dedup.
- The instance forwards these facts raw; the client folds the stream into a rendered category view.
- `hello` and the status response body carry a `signals` array holding the whole stream so far, in order. A client that connects late, or reconnects after the bounded event history evicted early events, folds the same input as a full-stream client.
- The signal set is bounded by init's structure (a fixed set of steps and nine categories), so the replay is safe to carry in full.
- A client re-folds from the `hello`/status replay and drops any live frame whose `seq` is at or below the replay's `last_seq`.

```json
{ "signal": "step_started", "step": "provider_configure", "seq": 12, "session_id": "...", "type": "signal" }
{ "signal": "step_finished", "step": "provider_configure", "disposition": "executed", "error_code": "init.provider_write_failed", "seq": 13, "session_id": "...", "type": "signal" }
{ "signal": "category_applicability", "category": "mcp", "applicable": false, "source": "probe", "reason": "agent does not advertise MCP support", "seq": 14, "session_id": "...", "type": "signal" }
{ "signal": "category_settled", "category": "agent", "value": "opencode", "seq": 15, "session_id": "...", "type": "signal" }
{ "signal": "category_provisionally_settled", "category": "mode", "value": "default", "seq": 16, "session_id": "...", "type": "signal" }
{ "signal": "category_failed", "category": "skills", "code": "init.skills_install_failed", "seq": 17, "session_id": "...", "type": "signal" }
{ "signal": "provider_check", "outcome": "failed", "code": "prompt_failed", "status_code": 401, "reason_category": "client_error", "seq": 18, "session_id": "...", "type": "signal" }
{ "signal": "provider_check", "outcome": "passed", "code": "ok", "agent_test": { "phase": "done", "elapsed_ms": 5210, "fs_check": "ok", "session_delete": "deleted" }, "seq": 19, "session_id": "...", "type": "signal" }
```

- `error_code` is present only on a failed step. `reason` is present only on an inapplicable verdict. A `category_settled` `value` is `null` for a settlement that wrote nothing.
- `source` is one of `args`, `registry`, `probe`, `discovery`, `discovery_unavailable`.
- `provider_check.outcome` is `passed`, `failed`, or `skipped`, and `code` is the `acps agent test` outcome code verbatim (`ok`, `prompt_failed`, `prompt_timeout`, `agent_spawn_failed`, `agent_unsupported`, and the rest). `status_code`, the upstream HTTP status, and `reason_category` appear only with `prompt_failed`, `status_code` only when the upstream status was found. The fold takes no category from it.
- `provider_check.agent_test` appears only on a `provider_check_testflight` run. `phase` is `spawn`, `initialize`, `session_new`, `session_config`, `prompt`, `fs_check`, `cleanup`, or `done`; `fs_check` is `ok`, `failed`, or `skipped`; `session_delete` is `deleted`, `cleanup_failed`, `unsupported`, or `skipped`; `elapsed_ms` is the turn's wall time.
- Settlement values are ids and secret ref names only (the provider settles with the configured provider id, not the key behind it), never secret values.

#### Signal Fold Model

The fold produces all ten categories in this order: `agent`, `provider`, `model`, `mode`, `effort`, `workspace`, `native_config`, `mcp`, `skills`, `deps`. Each takes a `status`, resolved in the precedence below. A category qualifying for more than one takes the first that matches.

- `failed` carries the typed error `code` that broke the lane. A lane that broke did run, so failure outranks a `not_applicable` verdict that arrived before it.
- `not_applicable` means this run has no such lane (`registry` says the agent takes no provider, a `probe` found no MCP support, `discovery` found no modes, the operator skipped workspace init). A `reason` names what ruled the lane out; it is the only status that carries one. Authority is ranked: a `probe`, `discovery`, or `discovery_unavailable` verdict is the installed harness talking, so a later `registry` claim never revives the lane.
- `awaiting_input` means the pending prompt belongs to this category. The client derives this from `pending_input` by mapping the prompt's `kind` to a category:
    - `agent` → `agent`
    - `provider_id`, `provider_name`, `base_url`, `api_key_ref`, `provider_api_key_value` → `provider`
    - `model` → `model`; `mode` → `mode`; `effort` → `effort`
    - `native_config_review` → `native_config`
    - the MCP prompts (`mcp_add`, `mcp_transport`, `mcp_row_action`, the `mcp_stdio_*` and `mcp_http_*` kinds) → `mcp`
    - every other kind maps to no category and leaves nothing awaiting, covering the secret-ref, testflight, config-source, custom-agent, skills, dependency, data-source, and update-policy prompts
    - A prompt awaits from its `input_required` until the matching `input_accepted`, or until the wizard abandons it to service a discovery revision, which the client observes as a new `input_required` for the same kind. At most one category holds `awaiting_input`, since there is one pending input at a time.
- `settled` means done, with an optional `value` naming what was written.
    - A settlement (`category_settled`) and a failure are this run's own evidence and are never withdrawn as inapplicable. A settled lane still moves to `failed` if the step behind it breaks afterwards.
    - A lane may return to `awaiting_input` and settle again while the discovery phase is open: a revised model re-issues the mode, effort, and `config_option` prompts, and each re-settles with a fresh `category_settled`. The latest settlement for a category wins, so the fold needs no special case.
    - A `category_provisionally_settled` value is read off configuration that predates the run, and is what a resumed or fully declared run reports for its provider, model, and mode lanes. It is withdrawn, value and all, when a `probe` or `discovery` verdict finds the installed agent no longer has the lane. It is never withdrawn merely because that live check could not be made (`discovery_unavailable`).
- `blocked` means waiting on the category named in `blocked_on`. `provider` waits on `agent`, `model` on `provider`, `mode` and `effort` on `model`, and both `mcp` and `skills` on `agent`. `workspace`, `native_config`, and `deps` wait on nothing.
- `ready` means applicable, unblocked, and not yet settled.

The client also folds `current_step` from the `step_started`/`step_finished` stream: the last step named, using the step-kind vocabulary (`agent_install`, `capability_probe`, `mcp_configure`, `provider_configure`, and so on), `null` before the first step.

- Steps with no category of their own move no category.
- A `step_finished` with no `error_code` settles the step's category if nothing else did. The `init_complete` step settling successfully sweeps every still-open applicable lane to `settled`. A failed final step runs no sweep.
- `step_finished.disposition` is `executed`, `skipped`, or `background`. `background` means the step launched work that continues after the step returned.
- Cross-cutting prompts that belong to no category (`secret_ref_value`, `testflight_confirm`, and the other setup kinds) leave nothing awaiting input.
- A failing step emits `step_finished` with an `error_code` before the terminal `error` frame. The fold badges the step's category `failed`, unless another lane already claimed that same code (`provider_configure` covers the provider, model, mode, and effort lanes, so whichever broke badges itself) or the lane is one this run does not have. Those two guards keep a step error from inventing or duplicating a badge; there the `error` frame carries the failure alone.
- A specific lane may also fail on its own through a `category_failed` signal emitted by the code that owns it (a provider write, say), which the fold applies unconditionally.
- A failure that owns no running step emits no category-bearing signal at all.
- The frontier freezes with the session: once it is cancelled, closed, errored, or awaiting result acknowledgement, no later `signal` is recorded and the replay in `hello` and the status route stops growing. The terminal frame is the last word on what the run settled.

#### Init Session Lifecycle

- A run that issued a discovery prompt, or asked for a provider check, parks in `awaiting_discovery_close` after the forward pass. The session stays active there, revisions are still accepted, and the run continues once the client sends `close_discovery` or posts its REST twin. Reaching `--idle-timeout` in that state cancels with reason `discovery_close_timeout`, regardless of connected WebSockets.
- After `result`, the session remains `completed_awaiting_ack`. If the WebSocket drops before acknowledgement, the backend reconnects and sends `replay_result`. `ack_result` is terminal: the server clears the in-memory handoff payload, closes the session, and exits successfully.
- A failure after key handover still delivers a `result` frame (with `"status": "failed"` and any freshly generated keys) through the normal result/ack path.
- A failure with no result payload to deliver, meaning one that happened before key handover completed, parks instead: the session enters `errored` and the server stays up so the backend can learn the typed failure instead of a dead port.
    - The `error` payload is available through the status route, the reconnect `hello` frame, and `replay_error`. `ack_error` releases the server, which exits non-zero.
    - `cancel` is a no-op on a parked failure, like on an un-acked result.
    - If no `ack_error` arrives within a 2-minute grace (enforced regardless of `--idle-timeout` and of connected WebSockets), the server expires the error with reason `error_ack_timeout` and exits non-zero on its own.
- The server also self-terminates abandoned sessions:
    - After `--idle-timeout` (default `15m`) with no connected WebSocket and no API activity, or once `--max-lifetime` elapses, the session is cancelled (reason `idle_timeout`/`max_lifetime`).
    - Any un-acknowledged result is discarded, attached WebSockets are closed server-side after the final event, and the process exits non-zero.
    - This applies even when a limit is reached before any session was created; the pre-session idle clock runs from the last authenticated API call.
    - A WebSocket disconnect restarts the idle clock, leaving the full timeout for the documented reconnect-and-`replay_result` flow.

### `POST /v1/init/sessions/{id}/cancel`

- Tier: `init`
- Request: none.
- Response: the post-cancel `{session_id, status}`.
- Errors: none route-specific.
- Notes: cancels the active session with reason `backend_cancel`. A no-op on a session already `closed`, `cancelled`, `errored`, or `completed_awaiting_ack`.

### `POST /v1/init/sessions/{id}/native-config/cancel`

- Tier: `init`
- Request: `{operation_id, revision}`.
- Response: standard envelope.
- Errors: `409 init.result_unavailable`, returned unless a result is awaiting acknowledgement (see [init.md](../init.md)).
- Notes: cancels a queued native-config import or rolls back the latest applied one.

### `POST /v1/init/credential`

- Tier: `init`
- Request: `{ "secrets": [{ "name", "value" }], "namespace", "apply": { "schema_version", "revision", "desired" } }`. Unknown fields are rejected.
    - `secrets`: flat-store secrets written before the managed apply resolves, so a `source_refs` entry in `desired` may reference a name this same body deposits. At most 16 entries, each value at most 16 KiB.
    - `namespace`: the managed-state extension namespace the apply targets. It must resolve to a declared `type = "managed-state"` instance in the runtime config, so the platform declares that extension through the `extensions` field of the session request.
    - `apply`: the admin-tier managed-state apply body verbatim, as accepted by `POST /v1/admin/extensions/{name}/apply`; the `selection` key semantics carry over unchanged. Only `kind: "provider-credential"` is accepted here; any other kind is `400 request.invalid_param`.
- Response: `{ "secrets_written", "applied_revision", "outcome" }` in the standard success envelope. `outcome` is `applied`, `cleared`, or `noop`.
- Errors:
    - `409 init.config_not_ready`: no runtime config exists yet; retry once the session has staged one.
    - `404 extensions.not_found`: `namespace` does not resolve to a declared `type = "managed-state"` instance.
    - `409 extensions.revision_conflict`: revision-ordering conflict against the namespace watermark.
    - `400 extensions.state_ownership`: the desired state touches entries owned by the operator or another namespace.
    - `400 request.invalid_param`: ref-name shape, count, size, or duplicate-name violations; the error never echoes a rejected value.
- Notes:
    - Secret writes and the managed apply commit under one lock, so a fresh-from-disk store read (model discovery, `/v1/models`) and the serve process's shared in-memory handle (the init provider lane) each observe both or neither. An identical replay at the same revision is a `noop`.
    - Values are opaque to acp-stack, stored verbatim, and never replayed through status, events, or errors.
    - The deposit lands while an init session runs: a previously soft-passed provider ref resolves on the next read, switching the provider lane to live resolution without restarting the session.
    - Deposits are accepted whenever the bootstrap server runs and a runtime config exists, including before a session starts or after one completes, under the same bootstrap token.

## Config And Secrets

The API withholds secret values from every response. Auth keys live outside the secret store.

### `GET /v1/config/export`

- Tier: `session`
- Request: none.
- Response: `{ "toml", "revision" }`. `toml` is the current canonical TOML with secret refs only; `revision` is its lowercase hex SHA-256, which `POST /v1/config/import` takes quoted as an `If-Match` entity tag.

### `POST /v1/config/validate`

- Tier: `session`
- Request: raw TOML.
- Response: validation result. Nothing is written.
- Errors: unparseable TOML returns `400 config.invalid` with `details.line`, `details.column`, and `details.reason` (see [Error Codes](api.md#error-codes)).

### `POST /v1/config/import`

- Tier: `admin`
- Request: canonical TOML; supports `dry_run=true`. An optional `If-Match` header follows RFC 9110: `*`, or a comma-separated list of one or more entity tags in which empty list elements are ignored. The `revision` from `GET /v1/config/export` is sent quoted, as in `If-Match: "<revision>"`.
- Response: untyped import response (not covered by the JSON Schema): `{ "imported": true, "local_session_auth", "restart_required" }`.
    - `restart_required` is `false` when the import changes nothing outside `[dependencies]`, since the dependency routes read the config on disk; any other change answers `true`.
- Errors:
    - Unparseable TOML returns `400 config.invalid` with the same `details` as `POST /v1/config/validate`.
    - `400 request.invalid_param` (field `If-Match`) is returned for a header outside that grammar, including a bare unquoted revision.
    - `409 config.revision_mismatch` is returned when no strong entity tag in `If-Match` names the on-disk config's revision, so an export, edit, and import never overwrites a config write that landed in between. A weak tag (`W/"..."`) never matches. The caller exports again and reapplies its edit. An on-disk config that fails to load returns that load error.
- Notes:
    - Validates and writes canonical TOML. The revision check and the write run under the cross-process config mutation lock that every config writer takes, the daemon's routes and the `acps` commands alike, so no config write lands between them.
    - Without `If-Match`, the import replaces the config unconditionally. `dry_run=true` ignores the header.

### `GET /v1/secrets`

- Tier: `admin`
- Request: none.
- Response: secret names only.

### `POST /v1/secrets`

- Tier: `admin`
- Request: a secret name and value.
- Response: standard envelope.
- Notes: stores or replaces a secret value.

### `DELETE /v1/secrets/{name}`

- Tier: `admin`
- Request: none.
- Response: standard envelope.
- Notes: deletes a secret. A secret a `secret-environment` managed-state entry still names answers `409` `secrets.referenced`.

### `POST /v1/auth/session-key/regenerate`

- Tier: `admin`
- Request: none.
- Response: the new plaintext session key, returned once.
- Notes: replaces the session verifier.

### `PUT /v1/auth/local-session-access`

- Tier: `admin`
- Request: the new `[local].session_auth` value.
- Response: standard envelope.
- Notes: sets `[local].session_auth` and applies it to the running daemon.

### `POST /v1/admin/extensions/{name}/apply`

- Tier: `admin`
- Request: `{schema_version, revision, desired}`.
- Response: standard envelope.
- Errors:
    - `404 extensions.not_found` is returned when `{name}` does not resolve to a declared `type = "managed-state"` instance.
    - `409 extensions.revision_conflict` reports a revision-ordering conflict.
    - `400 extensions.state_ownership` reports a provenance refusal.
    - `400 request.invalid_param` is returned for a provider id that is neither mapped nor configured as a custom provider, a `desired.kind` other than the namespace's declared capability, a `secret-environment` entry whose name another source sets or whose ref is not stored, and a `provider-credential-set` the Agent cannot run: more than 16 or repeated selections, two selections with different values for one env var, or an Agent config the set would make invalid.
- Notes: the managed-state extension seam. Applies one managed-state registry revision to the named extension namespace. Full contract in [extensions.md](../extensions.md).

## Agent And Providers

### `POST /v1/agent/install`

- Tier: `admin`
- Request: none.
- Response: the `install` object with `outcome` of `installed` or `already_present`. The same object is embedded in the `POST /v1/agent/switch` response and is the body of `POST /v1/array/targets/{id}/install`.
- Notes: installs the configured supported agent. This is the live-progress surface pair for `GET /v1/installer/runs?active=true&agent=<id>`; installs can run for minutes.

### `POST /v1/agent/update`

- Tier: `admin`
- Request: optional `{ "force": bool, "components": { "harness": { "version": string?, "archive": { "url", "sha256", "byte_size" }? }, "adapter": { ... } } }`; every key is optional.
    - `force` (default `false`) reinstalls even when the resolved target version matches the installed one.
    - Absent `components` updates every component to its latest release. Present `components` updates only the named components, each to its `version`, else to its latest release. `harness` is the agent CLI: the `install` step of a native agent and the `harness` step of an adapter agent. A named component the agent has no step for is a no-op; a selection with no step at all returns zero steps and leaves a running agent up.
    - A `version` takes precedence over `[agent].harness_version` and resolves on the github and npm lanes as the pin does. A `version` requested for a component without either lane reports its step `failed`, with a `message` naming the install method.
    - An `archive` installs that HTTPS archive as `version`, which it requires, in place of a release lookup: downloaded without credentials, refused unless it is exactly `byte_size` bytes with hex `sha256`, and laid out by the component's catalog archive lane with no fallback to another lane. The installer row records method `github` and the given `version`. A component whose catalog entry has no archive lane returns `400` `agent.archive_unsupported`.
    - A file at `~/.cache/acp-stack/agent-archives/<lowercase sha256>` that is exactly `byte_size` bytes with that sha256 is installed in place of the download. A missing, unreadable, or mismatched file falls back to the download. The init create body's `agent_components` follows the same rule.
- Response: the updater report `{ "agent_id", "updated", "skipped", "reason"?, "skip_code"?, "steps": [{ "step", "status", "method"?, "installed"?, "latest"?, "message"? }] }`.
    - A skipped report carries `skip_code` beside the prose `reason`: `agent_busy` when the agent stayed up, `not_managed` for a non-registry agent.
    - Step `status` is `updated`, `up_to_date`, `skipped`, or `failed`.
    - `installed` is the version before the update and `latest` the resolved target (github/npm only, because apt and native updates have no capturable version).
    - `up_to_date` is a first-class no-op success.
- Errors: only infrastructure errors (unreadable registry, state open failure) produce an error envelope. Failed steps still return `200` with per-step `failed` status and `message`.
- Notes:
    - Runs the same managed update path as the auto-update timer, synchronously, for the configured agent (harness, plus adapter when the registry pairs one).
    - Works with `[agent.auto_update]` disabled or absent, which is the intended mode for platforms that own update scheduling themselves.
    - A running agent is stopped for the update and started again once it settles, under the same safety rule as `POST /v1/agent/restart?require_idle=true`: a session with a turn or permission in flight blocks the stop, and the route returns `200` with `skipped: true` and `skip_code: "agent_busy"`. Config and secrets resolve before the stop, so a broken config fails the request with the agent still up. A stop that fails midway propagates as an error envelope with the agent already down, and the next session request starts it again.
    - A starting, stopping, or already-updating agent is never touched: the route returns `200` with `skipped: true` and `skip_code: "agent_busy"`, including for a second update request arriving while one is in flight. Callers may retry safely.
    - A failed post-update restart is logged and left to the next session request, which starts the agent on demand (a target with `restart = "never"` needs a manual start instead); the update report still stands.
    - A non-registry (escape-hatch) agent likewise returns `200` with `skipped: true` and `skip_code: "not_managed"`. An agent CLI kept by `acps init --existing-agent use-existing` is left in place, `force` included: its step reports `skipped` with the kept version as `installed` and no `method`.
    - A `harness_version` pin constrains the update target the same way it constrains install: the pin is used instead of the latest release (harness component, as the GitHub Release tag on the github lane, else as the npm version with one leading `v` dropped when a digit follows it). A pinned agent already at its pin reports `up_to_date`. A requested `version` resolves the same way for either component.
    - Each run records `agent.update.started` plus a terminal `agent.update.finished`/`agent.update.skipped`/`agent.update.failed` lifecycle event, payload-tagged with `"trigger": "api"` to distinguish it from the timer's runs. An `agent.update.skipped` payload carries the report's `skip_code`. These surface in `GET /v1/agent/status` `lifecycle_events`.

### `POST /v1/agent/start`

- Tier: `admin`
- Request: none.
- Response: `{ "started_at", "capabilities", "pid"? }`. `capabilities` is the handshake snapshot described under `GET /v1/agent/capabilities`, versions included.
- Notes: starts the supervised agent process. Uses the current `[agent]` config and the shared resolved environment, including selected provider credential bundles.

### `POST /v1/agent/stop`

- Tier: `admin`
- Request: none.
- Response: standard envelope.
- Notes: stops the supervised agent process. The loaded provider snapshot is cleared on stop or exit.

### `POST /v1/agent/restart`

- Tier: `admin`
- Request: query parameters `require_idle=true` and `auto=true`.
- Response: an object whose `outcome` names its shape.
    - `restarted`: `{ "outcome", "stopped_at", "started_at", "prior_exit_status"?, "capabilities", "pid"? }`, with the same handshake snapshot as `GET /v1/agent/capabilities`.
    - `blocked`: `{ "outcome", "restarted": false, "target_id", "blockers": [...] }` when `require_idle=true` is set and a blocker holds the restart. Blocker rows match `GET /v1/agent/restart-blockers`.
    - `queued`: `{ "outcome", "queued": true, "already_queued", "target_id" }` for `auto=true`. `already_queued` is true when a queued restart for the target was already waiting.
- Notes:
    - Restarts the supervised agent process. Start/restart uses the current `[agent]` config and the shared resolved environment, including selected provider credential bundles. Provider/model changes that require process reload are applied after restart.
    - `require_idle=true` returns blockers instead of restarting when active sessions have in-flight prompts or pending ACP permission requests.
    - `auto=true` queues a restart that runs once the same blockers clear.

### `GET /v1/agent/restart-blockers`

- Tier: `admin`
- Request: none.
- Response: `{ "target_id": "...", "blockers": [...] }`.
    - Blocker rows include `session_id`, `target_id`, `state`, and either prompt fields (`prompt_id`, `prompt_status`, `prompt_stop_reason`) or `permission_id`.
    - `state` values are `prompt_sent`, `working`, `permission_required`, and defensive `blocked`.
    - `prompt_status`, when present, is `pending` or `running`.
- Notes: returns active-session blockers for guarded restart.

### `POST /v1/agent/switch`

- Tier: `admin`
- Request: `{ "agent_id": "<id>", "provider": "<optional-provider-id>", "api_key_ref": "<optional-ref>", "model": "<optional-model-id>", "drop": false }`.
    - `model` commits a model in the same write and restart as the harness or provider change. An absent or `null` `model` names none.
- Response:
    - `provider_status` is one of `not_applicable`, `reused`, `set`, `selected`, `resumed`, `no_op`, or `unchanged`. `unchanged` reports a committed model-only request.
    - `model` is the committed model, from the provider slot, else the root. It is omitted when none is configured, on every path including `no_op` and `resumed`. A client that sent `model` and got no `model` back is talking to a release without model support on this route.
    - `set_model: true` and the `follow_up` hint appear only when the committed config has no model and the agent supports model selection. HTTP clients act on `set_model` by sending a switch with `model`.
    - The embedded `install` carries `outcome` of `installed` or `already_present`.
    - `models` entries are `{ "value" }` objects, the same entry shape as `GET /v1/models`. They carry the different-target discovery probe's advertisement and are empty on every other path.
    - Skill migration is reported as `skills_port` when the source and target skills directories differ: `status` of `shared`, `copied`, or `none_found`, with `copied`/`overwritten` entries, plus `kept_unmanaged` entries for same-named target skills that carry no managed marker and are therefore left untouched.
    - When the target declares a separate skills discovery directory, `skills_link` reports `linked`, `unchanged`, `conflicts`, `pruned`, and per-skill `errors` entries from the symlink refresh. A failed refresh does not fail the switch and is reported as `skills_link_error` instead.
    - Source cleanup failures are reported as `cleanup_errors` without rolling back a successful switch.
- Errors:
    - `409 agent.switch_conflict` is returned for a same-target retry before the config write whose recomputed candidate does not match the journaled fingerprint, and for a post-commit retry naming a different `model`.
    - `500 agent.switch_journal_corrupt` reports an unreadable journal.
    - `400 request.invalid_param` is returned for a same-target request carrying `drop`, a same-target `api_key_ref` without `provider`, or a provider the named agent does not support.
    - `400 request.invalid_param` with field `model`, never echoing the value, is returned for a model the target does not advertise, an agent without model selection, a blank or space-padded value, a model-only body on an agent that needs a provider and has none, and a model on an existing Array target.
    - `502 agent.initialize_failed` is returned when the discovery probe that resolves `model` fails or times out, and nothing is committed. It is also returned when the agent the switch starts fails to initialize; the config write has landed, and a retry resumes.
- Notes:
    - The route validates provider compatibility, copies compatible provider secret refs when the target expects a different default ref, installs the target harness, provisions agent-owned config, discovers ACP-advertised model values when the target supports model selection, writes canonical config, restarts the supervised agent, and optionally removes source agent-owned config. A body naming `provider` restarts the agent: it stops a running agent, starts a stopped one, and answers once the new agent has initialized. Any other body restarts the agent only if it was already running.
    - A different-target `model` is resolved against the target's discovery probe of its model-free config, matched with the agent-native provider id so bare and provider-prefixed ids store the same value. The agent-owned config is then provisioned again with the resolved model. A harness whose model `acps agent set --model` takes verbatim gets the value as sent, with no probe.
    - The model is stored in the provider slot when a provider is set, otherwise in the root.
    - A request refused before the commit step (a rejected model, a probe failure or timeout) leaves `acps-config.toml` and the journal unchanged. A failure inside the commit step before the config write keeps its `planned` journal, so a retry must reproduce the same candidate or gets `409 agent.switch_conflict`.
    - After any failure before the config write, a same-target request provisions agent-owned config again from the committed config. On a different target, the target's newly provisioned files stay; they are inert while the committed config names the source harness, and the next switch to that target provisions them again. A failure after the config write leaves the agent-owned files matching the written config, and a retry resumes the switch.
    - `drop` does not delete secrets, installed harnesses/adapters, or sessions.

### `PUT /v1/agent/launch-env`

- Tier: `admin`
- Request: `{ "env": { "<NAME>": "<value>" } }`, the whole launch-env overlay. It replaces the stored one; `{ "env": {} }` clears it.
- Response: `{ env, agent_environment }`: the stored overlay, and `live` when the running adapter took it through the [launch env extension](../acp/acp-bridge.md#launch-env-local-extension) or no Agent runs, else `restart_required` (an adapter without the extension, a launch under way, providers already waiting on a restart, or a failed push).
- Errors: `400 request.invalid_param` with field `env` for more than 16 variables, a name outside `[A-Za-z_][A-Za-z0-9_]*` or over 128 bytes, a value over 16 KiB or holding a NUL byte, and a name another spawn source sets: a runtime-managed name or namespace, a provider credential, `[workspace.sandbox].workload_env`, a network provider's `workload_env`, or `[agent].env`.
- Notes:
    - The overlay is stored in the runtime home and layered into every agent adapter spawn, crash respawns included.
    - Each launch-env push, this route's and a provider credential apply's, carries the provider env and the overlay together, and unsets an overlay name the running adapter was spawned with once the overlay drops it.

#### Same-Target Reconfigure

A body naming the target that is already primary and carrying `provider`, `model`, or both reconfigures that target in place, bounded by the per-agent support matrix. The harness stays in place, so the request runs provider and model resolution, the endpoint-override survival check, the config commit, agent-owned config provisioning, and the runtime re-apply.

- Response: `provider_status` of `set` when `provider` is named and `unchanged` for a model-only body, `old_agent_id` equal to `agent_id`, `provider` and `api_key_ref` from the committed config, `restarted`/`restart_started` from the commit (`restarted` is `true` for a body naming `provider`), and `install`/`skills_port`/`skills_link` omitted because the harness is unchanged.
- A body naming the provider id already configured keeps the committed model when `model` is absent, whatever `api_key_ref` it names, and stores a root `agent.model` in the provider slot. A body naming a different provider id without `model` clears the model.
- A model-only body keeps the provider, active providers, API-key ref, and env as committed. An agent that selects a mapped provider needs one configured first.
- With `model`, a provider change provisions the model-free candidate, probes it, resolves the model, and provisions again. A body keeping the provider id and ref, or naming only `model`, probes the committed agent-owned config first and provisions once.
- A body naming `provider` always re-provisions the agent-owned config from the store and restarts the agent, including a repeat of the committed selection, so a stored credential whose value changed reaches the agent.
- With no intervening config change, a model-only body repeating the committed model is a side-effect-free `no_op`: the canonical candidate, including the resolved model, is compared against the on-disk canonical config and an identical result commits nothing. On an agent that resolves models through discovery, that `no_op` costs one probe.
- A missing credential for the new provider and a provider the agent does not support are rejected before anything is written.

#### Switch Journal And Retry Semantics

The switch is journaled at `agent-switch.json` beside the canonical config so retries converge instead of failing as "already configured".

- The journal records the old/new target ids, the target agent id, a SHA-256 fingerprint of the canonical candidate config, whether the switch restarts the agent (it was running, or the body names `provider`), a phase, and the `model` the request named, as sent.
- The phase advances `planned` (written before the session rename and config write) → `committed` (after the config write and runtime refresh) → `runtime_applied` (after the stop/start re-apply) → `completed` (after optional source cleanup). The completed journal is retained and overwritten by the next switch.
- A same-target retry of an incomplete switch whose config write already landed resumes at the runtime re-apply with the journaled `was_running`. The pre-commit steps (install, provisioning, model discovery) keep their original results. The response reports `provider_status: "resumed"` with the pre-commit fields (`install`, `provisioned`, `models`, `secret_migrations`) omitted or empty.
- A same-target retry before the config write re-runs the full pipeline, but only if the recomputed candidate matches the journaled fingerprint; a mismatch is `409 agent.switch_conflict`.
- A same-target provider reconfigure records both target ids identically, and the agent id it commits is the one already on disk, so its commit marker is the candidate fingerprint rather than the agent id.
- A post-commit retry of an interrupted provider reconfigure must name the committed provider selection. A retry carrying different provider flags fails with `409 agent.switch_conflict` instead of silently adopting the journaled selection.
- A post-commit retry naming `model`, for any interrupted switch, must name the model exactly as the interrupted request spelled it. A different value, a bare id where the request sent a provider-prefixed one or the reverse, or a journal with no recorded model fails with `409 agent.switch_conflict`. A retry naming no `model` resumes.
- A pre-commit retry naming `model` converges when its resolved candidate matches the journaled fingerprint, so bare and provider-prefixed spellings of the same model both converge.
- A retry of a completed switch is a side-effect-free no-op success reporting `provider_status: "no_op"` with `restarted: false`, so there is no rewrite and no stop/start. A retry that carries `provider`, `api_key_ref`, or `model` is planned afresh instead, so a new selection for the same target still applies. A planned-afresh retry carrying `provider` restarts the agent; one carrying only `model` converges on its byte comparison.
- Any different-target switch while a journal is incomplete, and any unreadable journal (`500 agent.switch_journal_corrupt`), fails rather than abandoning or compounding the in-flight switch.
- A bare same-target request (no `provider`, `api_key_ref`, `model`, or `drop`) with no incomplete journal to resume (journal absent, or completed for a target this request does not name) is accepted as already converged. It returns the same side-effect-free `provider_status: "no_op"` success as a completed-journal retry, without re-running install, provisioning, or the runtime re-apply.
- A same-target request carrying `provider` or `model` reconfigures that target in place; one carrying `drop`, or `api_key_ref` without `provider`, keeps its explicit-intent `400 request.invalid_param` rejection.
- On a post-commit resume, `--drop` source cleanup cannot be reconstructed (the source target was renamed away) and is reported in `cleanup_errors` instead of running.

### `POST /v1/agent/config/native/inspect`

- Tier: `admin`
- Request: `{ "filename": "...", "content": "..." }`, capped at 1 MiB. Callers cannot supply a destination.
- Response: the SHA-256 revision, managed candidate ids and paths, blocked paths with reason codes, unmanaged paths, executable categories, and warnings. It never returns uploaded values, commands, headers, or secrets.
- Notes:
    - Parses an uploaded global config and returns a redacted review manifest.
    - The configured harness determines both parser and destination:
        - Claude Code `settings.json` or `settings.local.json` → `~/.claude/settings.json` (a project-scope `settings.local.json` imports as user-scope settings)
        - Codex CLI `config.toml` → `~/.codex/config.toml`
        - OpenCode `opencode.json` or `opencode.jsonc` → normalized JSON at `~/.config/opencode/opencode.json`
        - Amp Code `settings.json` → `~/.config/amp/settings.json`
        - Pi `settings.json` → `~/.pi/agent/settings.json`
        - Goose `config.yaml` → `~/.config/goose/config.yaml`
        - Kimi Code `config.toml` → `~/.kimi-code/config.toml`
        - Hermes Agent `config.yaml` → `~/.hermes/config.yaml`
    - Amp imports MCP servers only (it is provider-opaque and its model lives in ACP session config, not settings).
    - Pi imports its `defaultProvider`/`defaultModel` selection but no MCP (Pi has no first-class MCP in its settings file). Pi accepts only `settings.json`: `models.json`/`auth.json` carry literal credentials and `!shell-command` exec semantics, and `trust.json`/`mcp.json` are out of scope.
    - Goose imports its `GOOSE_PROVIDER`/`GOOSE_MODEL` selection and `extensions` MCP servers (stdio `cmd`/`args`/`env_keys` and remote `streamable_http` uris). `builtin`/`platform`/`frontend`/`inline_python` extensions and any literal `envs` block, `GOOSE_MODE`/`GOOSE_ALLOWLIST` are permissions, and the `GOOSE_PLANNER_*` keys are managed-unsupported. Goose accepts only `config.yaml`: `secrets.yaml` holds keyring-fallback API keys and `permission.yaml` carries per-tool approval levels.
    - The imported provider and model flow through canonical `acps` config, never persisted as `GOOSE_PROVIDER`/`GOOSE_MODEL` in the residual. Provisioning re-derives those from canonical config into the same `config.yaml`.
    - Kimi Code imports the provider and model behind `default_model`: the alias's `[models.<alias>]` entry names a `[providers.<name>]` row, which maps to a catalog provider when its `type` and `base_url` match a row Kimi runs (a missing or unmatched `base_url` is incompatible). `default_model`, `models`, and `secondary_model` are consumed; `providers` and `services` are credentials; `default_permission_mode`, `default_plan_mode`, and `permission` are permissions; `hooks` stays in the residual as executable settings. MCP servers live in `mcp.json`, which is out of scope, and reach Kimi over ACP.
    - Hermes Agent imports `model.provider` and the model under `model.default` (or its `model` / `name` aliases, flattened from a `{provider, model}` mapping). `mcp_servers` stays native: the adapter advertises no ACP MCP passthrough, so Hermes loads the table from `config.yaml` gateway-wide and the residual keeps it verbatim. `model.base_url` and `providers.acps-managed` are consumed; `model.api_key` and header tables, `secrets`, `terminal.sudo_password`, and any `providers.<name>` entry carrying `api_key`, `key_cmd`, or `extra_headers` are credentials; `model.auth_mode` and `model.entra` are authentication state; `terminal` is sandbox; `toolsets` is dropped with a warning. A `custom`, `custom:<entry>`, `ollama`, `vllm`, `llamacpp`, or `auto` provider is reported incompatible; `custom:acps-managed` is acps's own provisioning ref and is dropped with a warning while the model still imports.

### `POST /v1/agent/config/native/import`

- Tier: `admin`
- Request: the inspected `revision`, repeatable candidate ids in `selected_managed_field_ids`, and `executable_settings_acknowledged`.
- Response: only `applied`, `queued`, `failed`, or `cancelled`, a sanitized canonical Agent projection, restart metadata, and a typed error code.
- Notes:
    - Applies the selected revision immediately or queues the complete transaction.
    - The executable-settings acknowledgement is required when the inspected revision contains unmanaged settings that can execute commands or load code.
    - A queued response means no live file has been changed; status and cancellation use its `operation_id`.
    - Terminal results stay queryable for 24 hours before pruning.

### `GET /v1/agent/config/native/import/{operation_id}`

- Tier: `admin`
- Request: none.
- Response: sanitized operation status and restart metadata.

### `POST /v1/agent/config/native/import/{operation_id}/cancel`

- Tier: `admin`
- Request: none.
- Response: standard envelope.
- Notes: cancels a queued import or rolls back the latest unchanged applied import. Cancel-of-applied rollback expires after 15 minutes.

### `POST /v1/agent/skills/add`

- Tier: `admin`
- Request: `{ "source": "<alias|github:owner[/repo]>", "skills": ["<name>", ...] }`.
- Response: the install report plus a `skills_link`/`skills_link_error` refresh.
- Errors:
    - `400 request.invalid_param` (field `agent`) is returned when the active agent is not a managed skills target.
    - `400 config.invalid` reports a missing or empty `skills` array.
- Notes:
    - Installs skills from a configured alias or `github:<owner>[/<repo>]` for the active agent. Downloads and installs each skill, skipping ones already installed.
    - The archive is fetched before the agent-config mutation lock is taken, which is held only for the copy into place.
    - Serializes with `POST /v1/agent/switch` through the agent-config mutation lock; `add` re-resolves the active agent under that lock before copying, so a switch that lands during the archive fetch redirects the install to the newly active agent.
    - Recorded as `skill.install` events in the runtime log.
    - Skill routes load config leniently (see source routes below).

### `POST /v1/agent/skills/remove`

- Tier: `admin`
- Request: `{ "skill": "<install-name>" }`.
- Response: `remove` plus the link refresh.
- Errors:
    - `404 agent.skill_not_installed` is returned when the name is not installed.
    - `409 agent.skill_install_target_conflict` is returned when the path exists but is not an acp-stack-managed skill (no `.acp-stack-managed` marker, or no regular `SKILL.md`). Manually added folders are never deleted.
    - `400 request.invalid_param` (field `agent`) is returned when the active agent is not a managed skills target.
    - `400 request.invalid_param` (field `skill`) reports a malformed `skill` name.
- Notes: deletes that skill and any emptied group directory. Recorded as `skill.remove` events in the runtime log. Serializes through the agent-config mutation lock like `add`.

### `POST /v1/agent/skills/sources/add`

- Tier: `admin`
- Request: `{ "alias", "github", "branch"?, "trusted"? }`.
- Response: the added source with the new source count.
- Errors: `400 request.invalid_param` reports a duplicate alias or an invalid field.
- Notes: registers a user skill source in `[[skills.sources]]`. Full config validation runs before the write. The write serializes through the agent-config mutation lock; it changes config only and installs nothing. Recorded as `skill.source_add` events in the runtime log.

### `POST /v1/agent/skills/sources/remove`

- Tier: `admin`
- Request: `{ "alias" }`.
- Response: standard envelope.
- Errors: `404 agent.skill_source_not_configured` is returned when the alias is absent.
- Notes: removes a configured user skill source. Serializes through the agent-config mutation lock; changes config only and installs nothing. Recorded as `skill.source_remove` events in the runtime log.

#### Skill Route Config Handling

All skill routes load config leniently, dropping individually invalid `[[skills.sources]]` declarations the same way daemon startup does. One bad hand-edited entry therefore leaves the routes that repair it fully usable. A `sources/*` write canonicalizes that view back to disk, healing dropped entries out of the file with a warning per entry.

### `GET /v1/agent/status`

- Tier: `session`
- Request: none.
- Response: identity, process state, and sanitized configured/loaded providers.
    - Carries `configured_providers`, `loaded_providers`, and `provider_restart_required`.
    - Provider records contain only provider id, selected alias, and emitted env names.
    - `lifecycle_events` includes the `agent.update.*` events recorded by `POST /v1/agent/update`.
- Notes:
    - When configured-provider resolution fails (missing, unselected, or corrupt credential) the endpoint still returns with `configured_providers` empty and a remote-safe `provider_error` message, so monitoring stays reachable in the broken state. `/v1/array/status` isolates this per target rather than failing the whole fleet.
    - The loaded snapshot is recorded after a successful spawn and cleared on stop or exit.

### `GET /v1/agent/capabilities`

- Tier: `session`
- Request: none.
- Response: `{ "agent_id", "adapter"?, "captured_at", "capabilities", "process_state" }`. The latest handshake snapshot when available.
    - `capabilities` is the same snapshot object the start/restart responses embed: `{ "protocol_version", "capabilities": {…ACP capability set…}, "agent_name", "agent_title", "agent_version", "agent_id", "harness_version", "adapter_id", "adapter_version", "fork_point", "native_session_files", "fork_keeps_cursors" }`. Every key is present; the string fields are nullable.
    - `native_session_files` is true when the agent's harness keeps a session store that `GET /v1/sessions/{id}/native-file` and `POST /v1/sessions/native-files` read and write. Pi Agent (`pi`) is the one such harness. An agent configured with its own session directory (`PI_CODING_AGENT_SESSION_DIR` or `PI_CODING_AGENT_DIR` in `[agent].env`, or `sessionDir` in `~/.pi/agent/settings.json`) reports `false`, and both routes answer `400 agent.native_sessions_unsupported`.
    - The inner `capabilities` map is the agent's `initialize` advertisement, unchanged. An agent that advertises `sessionCapabilities.fork` accepts a `message_id` on `POST /v1/sessions/{id}/fork`, and a given prompt qualifies once its `message_id_acknowledged` is true.
    - `fork_point` is the adapter's declared fork-point dialect from `data/agents.toml`: `jetbrains-air`, or `null` when none is declared. See [Fork Points](../acp/acp-bridge.md#fork-points).
    - `fork_keeps_cursors` is `true` when `data/agents.toml` declares that the adapter's session cursors name the same prompts in a fork, so a fork child's inherited prompts keep their cursors. See [Session Cursors](../acp/acp-bridge.md#session-cursors).
    - `agent_id` is the configured `[agent].id` the snapshot was captured from. `harness_version` and `adapter_version` are the installed versions from the latest successful installer rows (`harness`/`install` and `adapter` steps), read at the moment of capture; `adapter_id` is the adapter the agent was launched through. Each is null when there is nothing to report: native agents carry no adapter fields, a harness bundled by its adapter has no harness version, and shell-recipe installs record no version.
- Errors: `404 agent.not_initialized` occurs only when neither the init capability probe nor agent start has run.
- Notes: populated by the init capability probe as well as by agent start. Capabilities cannot change between process starts, so the snapshot and its versions describe one launch.

### `GET /v1/agent/config-options`

- Tier: `session`
- Request: none.
- Response: `{ "agent_id", "config_options" }`, the full advertised option set from a fresh provisional session, in the same entry shape as `GET /v1/sessions/{id}/config-options`. Includes the categories the typed lanes do not carry (`model_config`, `_`-prefixed customs, category-less options) and boolean kinds. The probe applies the configured model, and the options it returns are overlaid onto the `session/new` set by option id, so an adapter answering with only the options it touched still yields the full set.
- Errors: discovery failure is a hard error here. There is no catalog fallback, and an empty list would be indistinguishable from an agent that advertises nothing.
- Notes: each call spawns a provisional agent probe (same cost and timeout as `/v1/models`) that applies the configured model before reading the options, so callers should not poll it. The typed `modes`/`efforts` arrays on `/v1/models` remain the pickers for the `agent.mode`/`agent.effort` settings and are not deprecated by this superset.

### `GET /v1/agent/update/status`

- Tier: `session`
- Request: none.
- Response: `{ "agent_id", "managed", "reason"?, "pinned"?, "auto_update": { "enabled", "frequency" }, "components": [{ "step", "status", ... }], "features" }`.
    - `features` is the same list as `server.features` on `GET /v1/status` (see [Server Object And Feature Flags](#server-object-and-feature-flags)), so a caller that stores this body reads the `agent-update-components` gate from it.
    - `pinned` is the configured `harness_version` (harness/install step only).
    - `auto_update` reports the effective policy; an absent `[agent.auto_update]` section is reported as `enabled: false` with the default frequency.
    - Component `status` is `up_to_date` (`version`), `stale` (`installed`, `latest`), `unknown` (`reason`), or `not_installed`.
    - `managed` is false with empty `components` for a non-registry agent.
- Notes:
    - Returns installed, latest, pinned, and auto-update policy per managed component.
    - An upstream lookup failure degrades that component to `unknown` rather than failing the request.
    - Component comparison is always against the floating upstream latest, not the pin. A pinned agent sitting at its pin reports `stale` once upstream moves past it, while the update trigger still targets the pin and reports `up_to_date`. Callers rendering a pinned agent should compare `pinned` against the component's `installed` and treat `latest` as informational.
    - The `latest` lookups are live upstream calls (no caching). The npm client's timeout is 30 seconds per npm-backed component, so callers should set their request timeout above that.

### `GET /v1/agent/skills`

- Tier: `session`
- Request: none.
- Response: `{ "agent_id", "supported", "install_dir"?, "skills": [{ "name", "path", "source"?, "repo"? }] }`.
    - `source` is the source id recorded in the skill's managed marker at install time. It is absent for skills the user placed in the install root by hand (which `remove` refuses to delete).
    - `repo` is the GitHub `owner/repo` recorded alongside `source`, present when the marker carries a valid one.
    - `supported` is false and `skills` empty for an agent that is not a managed skills target.
- Notes: lists Agent Skills installed for the active agent.

### `GET /v1/agent/skills/catalog`

- Tier: `session`
- Request: none.
- Response: `{ "sources": [{ "id", "alias", "name", "repo", "trusted" }] }`, the configured user sources. An unconfigured runtime returns an empty array.
- Notes: enumerate a source's skills live through the source route.

### `GET /v1/agent/skills/source`

- Tier: `session`
- Request: `?source=<ref>`, which is a configured alias or `github:<owner>[/<repo>]`.
- Response: `{ "id", "repo", "branch", "trusted", "skills": [{ "selector", "name", "description"?, "path" }] }`.
- Errors: `400 agent.skill_install_invalid_source` reports an unresolvable ref.
- Notes: resolves the ref, then downloads the source and lists its skills plus metadata. Ad-hoc sources are untrusted; configured sources report their declared trust.

### `GET /v1/providers`

- Tier: `session`
- Request: none.
- Response: provider ids available for the configured agent.

### `GET /v1/models`

- Tier: `session` (also mounted on the `init` tier of `acps init serve`, where the bootstrap bearer token replaces the session key, so a hosted backend renders pickers while init is still running).
- Request: optional `?target_id=<id>` (alias `?target=`) query param selecting a non-default Array target, and optional `?model=<value>` naming the model the discovery probe applies.
- Response: `{ "agent_id", "source", "models": [{ "value", "display_name"?, "efforts"?, "group"? }], "modes": [...], "efforts": [...], "current": { "model", "mode", "effort" }, "catalog_error"? }`.
    - `modes` and `efforts` keep the agent's advertised order.
    - `current` holds the model, mode, and effort a session started on the probed model begins with. Session create applies a configured `agent.mode` or `agent.effort` only where the agent advertises it, so each lane reports the configured value when the probed advertisement offers it and the agent's own current value otherwise. Where the harness takes the model from its own config, `model` is the configured model. Where it also pins the effort there (Codex with OpenRouter), `effort` is the configured pin when the catalog lists it for that model. A lane with nothing to report is `null`.
    - `efforts` carries the agent's ACP-advertised reasoning-effort values (the `thought_level` session config option) and is empty when the agent exposes no such option. On the `acp_advertised` source, adapters advertise those values per model, so the list belongs to `?model=` when one is given, to the configured model otherwise, and to the model the probed harness booted with when neither is set. Entries in `models` carry no `efforts` there; one `?model=` call per model reports them. Where the harness pins the effort in its own config (Codex with OpenRouter), the catalog supplies `efforts` for the configured model and `?model=` does not redirect it.
    - On the catalog path each model may carry its own `efforts`, the reasoning-effort values the provider's listing reports for that model (OpenRouter's `reasoning.supported_efforts`); the key is absent for models without any.
    - `source` is `"provider_catalog"` when models come from the provider's live model listing (`models_url` in the embedded provider metadata, fetched with the stored API key and cached at `~/.config/acp-stack/provider-models.json`) and `"acp_advertised"` when they come from the agent's ACP `session/new` config options. On the `acp_advertised` source, `models` keep the agent's advertised order, each `display_name`, when present, is the ACP option name, and a model the agent advertised under a group carries that group as `group: { id, name }`.
    - `catalog_error` is present when the provider declares a model listing endpoint and the catalog fetch failed. It is redacted and cut at 1024 bytes. A cached catalog still serves `models` with `source: "provider_catalog"`. With nothing cached, the response falls back to ACP-advertised values, which is an empty `models` list for agents whose model is taken verbatim from on-disk config (Hermes Agent).
- Notes:
    - Lists model and mode choices from the provider catalog or ACP discovery.
    - The catalog serves only mapped providers of agents whose harness takes the model verbatim from on-disk config (Claude Code profiled providers, Codex with OpenRouter, Hermes Agent). Custom providers have no listing endpoint, and agents with real ACP discovery keep their advertised list.
    - On the catalog path an ACP discovery failure degrades to `modes: []` and `efforts: []` instead of failing the request.
    - `?target_id=<id>` (alias `?target=`) discovers against that Array target instead of the default (primary) target. The id is validated the way other agent-target inputs are, so with Array mode off any non-primary id (and an unknown id generally) is a `400 request.invalid_param`, never a silent fallback to the default.
    - `?model=<value>` is applied in the probe session before the options are read. A value the agent does not advertise, a harness that reads its model pin from on-disk config, or a rejected set each leave the probe on its own model and are logged rather than failing the request.
    - On the init tier the picker reads the on-disk config, which a fresh init writes early in the run (before agent install). A call made before init has staged the config returns `409 init.config_not_ready`; retry once setup has progressed past config staging.

## Array

### `GET /v1/array/status`

- Tier: `session`
- Request: none.
- Response: enabled flag, primary target, readiness, and per-target process/provider state.

### `GET /v1/array/targets/{target_id}/capabilities`

- Tier: `session`
- Request: none.
- Response: the latest ACP capability snapshot for one target.

### `POST /v1/array/targets/{target_id}/install`

- Tier: `admin`
- Request: none.
- Response: the `install` object (`outcome` of `installed` or `already_present`), same shape as `POST /v1/agent/install`.
- Notes: installs one target's harness.

### `POST /v1/array/targets/{target_id}/start`

- Tier: `admin`
- Request: none.
- Response: standard envelope.
- Notes: starts one target's process.

### `POST /v1/array/targets/{target_id}/stop`

- Tier: `admin`
- Request: none.
- Response: standard envelope.
- Notes: stops one target's process.

### `POST /v1/array/targets/{target_id}/restart`

- Tier: `admin`
- Request: query parameters `require_idle=true` and `auto=true`.
- Response: the `outcome`-tagged object of `POST /v1/agent/restart`.
- Notes: restarts one target's process.

#### Array Addressing Rules

- The `/v1/agent/*` routes operate on the Array `primary_target`.
- Session read and terminal routes address a specific target through the `target_id` query parameter (alias `target`).
- Session create, load, resume, and fork take `target_id` (alias `target`) in the JSON body. `POST /v1/sessions/{id}/prompt` takes it in the query.
- An unknown `target_id` returns `400 request.invalid_param`.
- With Array off, only the primary target is addressable for driving session ops, and start/restart of a non-primary target is rejected with `400`. Terminal ops (`close`, `cancel`) can still wind down a session on any stored target.
- See [array.md](../array.md) for the full Array model.

## Sessions

A session route answering `502 agent.request_failed` because the agent returned a JSON-RPC error carries that error in `details.acp_error` (see [Error Codes](api.md#error-codes)).

A subagent session, which the agent announces through ACP `subagent_update`, is read-only to clients: the prompt, commands, load, resume, fork, config-options, close, and delete routes answer it with `409 session.subagent_restricted`, and cancel runs only on the agent's grant (see [Subagent Sessions](../runtime.md#subagent-sessions)).

### `POST /v1/sessions`

- Tier: `session`
- Request: creates a new ACP session. Accepts optional `cwd` and `target_id` (alias `target`) in the JSON body.
- Response: the created session. May carry an `ignored` array (see capability-ignored rules below).
- Notes:
    - Session `cwd` values must be existing directories that canonicalize under `[workspace].root`. Stored CWD defaults are rechecked before reuse. A rejected `cwd` returns `400 prompt.body_invalid` with the message `session cwd is invalid` and the failed rule in `details.reason`.
    - Closed sessions cannot be loaded, resumed, forked, or prompted.

#### Capability-Ignored Rules (create/load/resume)

Session creation proceeds when a configured `agent.mode`, model, `agent.effort`, or `[agent.config_options]` entry falls outside the agent's advertised `session/new` config options:

- The session proceeds on the agent's default.
- The response carries an `ignored` array (`[{ "feature": "agent.mode"|"agent.model"|"agent.effort"|"agent.config_option", "value", "capability", "reason", "option_id"? }]`, omitted when empty).
- `option_id` is present only on `agent.config_option` records, naming the dropped map entry.
- A warn-level `session.capability_ignored` session event records the omission.
- A failure from setting an advertised option is still an error.

### `GET /v1/sessions`

- Tier: `session`
- Request: filters accept `limit`, time bounds, and range values. Duration suffixes such as `30m`, `12h`, `60d`, `8w`, `6mo`, and `1y` are interpreted relative to request time. `sync=true` runs the ACP session-list sync before reading. `parent_session_id=<id>` lists that session's direct subagents; without it the list holds root sessions only. `include_subagents=true` lists every session, subagents beside the roots; with `parent_session_id` it is `400 request.invalid_param`. `exclude_blank=true` leaves blank sessions out of the list before `limit` applies.
- Response: `{ sessions, agent_sync, feed_epoch }`.
    - The session object's `blank` is true for a session created through `POST /v1/sessions` that has no prompt yet, including one a later ACP session-list sync lists. A session the sync imported, a fork, and a subagent are never blank.
    - Each session carries `change_seq`, its position in the change feed, and `event_seq`, the `seq` of its newest event (`0` when it has none). The session object every `/v1/sessions` route returns carries both.
    - The session object's `subagent` is `null` except on a subagent session, where it is `{ parent_session_id, root_session_id, title, description, state, state_current, can_cancel }`. `state` is the ACP work state the agent last reported, verbatim. `state_current` tells whether the live agent connection reported it; agent restarts clear it. `can_cancel` is the agent's per-subagent `cancel` grant.
    - The session object's `background_tasks` lists the shell calls the session's agent moved to the background, newest first, at most 50: `[{ tool_call_id, title, cwd, state, exit_code, started_at, ended_at }]`. `state` is `running`, `exited`, or `lost`; `exit_code` is set once `exited`, `null` for a killed process. A subagent's tasks sit on the subagent's own row. The table is described in [state-logging.md](../state-logging.md).
    - The session object's `plan_progress` is `{ total, completed, in_progress }`, the entries of the latest plan the session's agent reported live, counted by status; the rest are pending. It is `null` until a plan arrives and after a plan without entries, and a subagent's sits on the subagent's own row. The columns are described in [state-logging.md](../state-logging.md).
    - `feed_epoch` names the change-feed epoch the `change_seq` values belong to (see `GET /v1/sessions/-/changes`).
    - `agent_sync` is `{ attempted, status, upserted, updated, synced_at }`, reporting the ACP session-list sync. `attempted` is true when this request ran it. `upserted` counts rows the reported sync inserted, `updated` counts stored rows it changed, and `synced_at` is when it finished.
    - `status` is one of:
        - `synced`: this request ran the sync.
        - `cached`: the counts and `synced_at` of the running agent's last successful sync, background or `sync=true`.
        - `pending`: the running agent lists sessions and no sync of it has succeeded yet. A failing sync is retried every interval.
        - `unsupported` or `not_running`: no sync runs, so the durable list may be stale.
- Notes:
    - Lists durable sessions. While the agent runs and supports `session/list`, acp-stack syncs its session list when the agent starts and then every `[prompts].sweep_interval` as read at that start, so a session the agent created elsewhere appears within one interval, or on `sync=true`.
    - A sync layers the listed metadata keys over the session's stored metadata, so stored config options, commands, and fork lineage stay. A listing without `updatedAt` leaves `updated_at` as stored.
    - A sync advances a row's `change_seq` when it changes a stored value.

### `GET /v1/sessions/-/status`

- Tier: `session`
- Request: `window=<duration>` from `1m` through `999h`. Defaults to a rolling `8h` activity window. `parent_session_id=<id>` reads that session's direct subagents; without it the rows are root sessions only. `include_subagents=true` reads every session, subagents beside the roots, and is refused with `parent_session_id` as on `GET /v1/sessions`.
- Response: compact windowed session turn status. Each row includes a derived `state`: `idle`, `prompt_sent`, `working`, `permission_required`, `done`, `stopped`, `error`, `cancelled`, `closed`, or `unknown`.
    - `done` means the latest prompt completed with `stop_reason = "end_turn"`.
    - A root reads `permission_required` while any session of its subagent tree has a pending ACP permission request. The row's `permission` is the oldest of them, and its `session_id` names the session that raised it.
    - A subagent row derives `state` from the work state its agent last reported: `running` is `working`, `requires_action` is `permission_required`, and `idle` maps its `stopReason` to `done` (`end_turn`), `cancelled`, `error`, `stopped` (any other reason), or `idle` (none). A state the live agent connection has not reported reads `unknown`.
    - `available` rows derive their `state` from activity like `active` rows do; the durable `status` field on the same row tells them apart.
    - A fork child's state starts from its own prompts: a new fork reports `idle` until it is first prompted.
    - A session reads `working` while its agent runs a turn it started itself, bracketed by `session_info_update` `_meta.acpStack.agentTurn` `{ "state": "running" }` and `{ "state": "ended" }`, unless a client prompt is in flight. The turn also ends when a client prompt starts, the agent process ends, or the session closes or detaches.
    - Each row carries `change_seq`, `event_seq`, and `plan_progress`, and the response carries `feed_epoch`, as on `GET /v1/sessions`.
    - `running` is `{ subagents, background_tasks, subagent_background_tasks, agent_turns }`, the work running now on the target's sessions, counted across all of them whatever the window, `limit`, or durable `status`: subagents last reported `running` or `requires_action` by the live connection, running background tasks of root sessions and of subagents, and agent-started turns.
- Notes: also exposed on the local Unix socket without bearer auth.

### `GET /v1/sessions/-/changes`

- Tier: `session`
- Request: `after=<change_seq>` (default `0`, the start of the feed) and `limit` (default 100, clamped to 1 through 1000). The floor of 1 keeps a page from coming back empty while changes remain, since a client stores `head` after a short page.
- Response: `{ changes, head, pruned_through, feed_epoch }`.
    - `changes` lists `{ session_id, change_seq, deleted }`, ascending by `change_seq`, for each session whose latest change is after `after`. A session appears once, at its latest change.
    - `deleted: true` marks a session removed by `POST /v1/sessions/{id}/delete`.
    - `head` is the last `change_seq` issued. `pruned_through` is the highest `change_seq` of a deletion tombstone pruned after its retention window. Both are read in the same snapshot as `changes`.
    - `feed_epoch` is a random 16-byte token, base64url, minted per process start, so a reader re-reads from `0` after any restart or restore.
- Notes:
    - A client keeps the highest `change_seq` it processed and passes it as the next `after`, together with the `feed_epoch` it was read under. A page shorter than `limit` holds every change through `head`, so the client can store `head` as its cursor.
    - Any write to a session advances its `change_seq`: event appends, prompt inserts and status changes, status and cwd changes, title and metadata updates, available-commands and config-option snapshots, plan progress, load, resume, close, delete, and raising or settling an ACP permission request.
    - The client re-reads the feed from `0` when the page's `feed_epoch` differs from its stored one, when `head` is below its cursor, or when its cursor is below `pruned_through`. On that full read, a session the client holds that the feed omits was deleted.
    - A checkpoint restore rolls the counter back with the database, so later writes reuse the rolled-back values. The runtime restarts to serve the restored database, and the restart's new `feed_epoch` sends every client back to `0`.

### `POST /v1/sessions/-/annotations`

- Tier: `session`
- Request: `{ "agent_session_id", "kind", "data" }`.
    - `agent_session_id` is the agent's own id for the session, the session object's `agent_session_id`.
    - `kind` is a dotted lowercase name of two or more segments of letters, digits, and underscores, such as `thekit.schedule`, at most 64 bytes.
    - `data` is a JSON object of at most 16 KiB serialized.
- Response: `{ session_id, event }`: the session the annotation landed on, and its row as `GET /v1/sessions/{id}/events` returns it.
- Errors:
    - `404 session.not_found` is returned when no session carries `agent_session_id`.
    - `409 session.no_turn_in_flight` is returned when no session carrying it has a prompt `pending` or `running`.
    - `409 session.agent_session_ambiguous` is returned when sessions on more than one target carry it, each with a turn in flight.
    - `400 request.invalid_param` is returned for a `kind` or `data` outside the rules above.
- Notes:
    - Appends one `session.annotation` row, level `info`, source `api`, payload `{ "kind", "data" }`, to the session whose turn is in flight, so a tool the agent ran during that turn reports into its transcript. The route writes this one kind (see [Session Lifecycle Event Kinds](../state-logging.md#session-lifecycle-event-kinds)).
    - The row takes the session's next `seq`, advances its `change_seq`, and goes out on its `sessions.{id}` topic, as every session event does. A fork that holds the turn carries it.
    - Served on the TCP listener alone.

### `GET /v1/sessions/{id}`

- Tier: `session`
- Request: none.
- Response: one session.
- Errors: `410 session.deleted` is returned for a session `POST /v1/sessions/{id}/delete` removed. Every per-session route except the delete route answers a deleted id the same way.

### `POST /v1/sessions/{id}/load`

- Tier: `session`
- Request: optional `cwd` and `target_id` (alias `target`) in the JSON body.
- Response: standard envelope with the capability-ignored rules above.
- Notes: loads an existing agent session. Explicit load/resume CWDs are stored after the agent accepts the call.

### `GET /v1/sessions/{id}/native-file`

- Tier: `session`
- Request: none.
- Response: `{ "filename", "content" }`, the agent's own file for this session as text. For Pi Agent the file is `<timestamp>_<agent_session_id>.jsonl` from any cwd directory of `~/.pi/agent/sessions/` in the workload home.
- Errors: `404 session.native_file_not_found` when the agent has written no file for the session; `400 agent.native_sessions_unsupported` when the session's agent has no known session store; `413 session.native_file_too_large` above 32 MiB.

### `POST /v1/sessions/native-files`

- Tier: `session`
- Request: `{ "filename", "content" }`, as `GET /v1/sessions/{id}/native-file` answers it.
- Response: the imported session, as `POST /v1/sessions/{id}/load` answers it, with `status: "available"`.
- Errors:
    - `400 session.native_file_invalid`: the filename is not one path component of the form `<stem>_<id>.jsonl`, the first line is not a session header, the header id differs from the filename id, or the header cwd is not absolute, contains `..`, or sits outside `workspace.root`.
    - `409 session.native_file_exists`: the agent session id already names a session of this target, or the store already holds a file for it.
    - `400 agent.native_sessions_unsupported` and `413 session.native_file_too_large` as the export answers them; the body also stays within the configured request size limit.
    - `502 agent.native_session_not_listed`: the agent's session list omitted the written file.
- Notes:
    - Writes the file into the running agent's store as the workload identity, creating the header cwd below `workspace.root` when missing, lists it into a row, loads it once so its history lands as session events, and detaches it. The answered `cwd` is the canonical spelling of the header cwd.
    - A failure after the write deletes the row as `POST /v1/sessions/{id}/delete` does, or removes the file when no row exists, then answers the original error.

### `POST /v1/sessions/{id}/resume`

- Tier: `session`
- Request: optional `cwd` and `target_id` (alias `target`) in the JSON body.
- Response: standard envelope with the capability-ignored rules above.
- Notes: resumes a session. Explicit load/resume CWDs are stored after the agent accepts the call.

### `POST /v1/sessions/{id}/fork`

- Tier: `session`
- Request: optional `cwd`, `target_id` (alias `target`), `{ "message_id": "<prompt message id>" }`, `{ "instructions": "<text>" }`, and `{ "trim": true }` (default `false`).
- Response: standard envelope.
- Errors: `501 agent.unsupported_capability` reports unsupported fork capabilities. `400 request.invalid_param` is returned when the fork point cannot be resolved for the running agent, and for `instructions` that are blank or over 8 KiB after trimming.
- Instructions: the trimmed text reaches the adapter as `_meta.acpStack.forkInstructions` on `session/fork` when it advertises that capability (see [Fork Instructions](../acp/acp-bridge.md#fork-instructions)). The child's prompt rows and conversation stay exactly what the fork holds.
    - The child's `metadata_json.fork.instructions_delivered` is `true` when the adapter received them and `false` when it does not advertise the capability. A fork without `instructions` carries no such key.
    - An undelivered fork still succeeds, and the child records a `session.fork.instructions_skipped` event.
- Trim: `trim: true` reaches the adapter as `_meta.acpStack.forkTrim: true` on `session/fork` when it advertises that capability (see [Fork Trim](../acp/acp-bridge.md#fork-trim)). It trims only the context the adapter gives its agent: the child's prompt rows, events and `inherited_event_seq` are those of a plain fork.
    - The child's `metadata_json.fork.trimmed` is `true` when the adapter received the trim and `false` when it does not advertise the capability. A fork without `trim: true` carries no such key.
    - An undelivered trim still forks, untrimmed, and the child records a `session.fork.trim_skipped` event.
- Notes: forks a session through ACP. Without `message_id` the fork carries the parent's settled history: the turns settled when the fork is dispatched. A turn still in flight at that moment, and one submitted while the fork request is outstanding, stay with the parent.
    - A turn the stale-prompt sweeper marked `stalled` counts as in flight while it is the newest, so the fork holds the turns before it.
    - When the newest settled prompt has a recorded session cursor and the adapter advertises `forkThroughCursor`, that cursor reaches the adapter as `_meta.acpStack.forkThroughCursorId`, so the agent's context ends at the same turn as the child's history (see [Fork Through Cursor](../acp/acp-bridge.md#fork-through-cursor)).
    - A fork taken while the session's first turn runs or is stalled holds no prompt and sends no cursor. When that turn settles before the adapter handles the fork, the agent's context holds it and the child's history does not.
- Breakpoint semantics: a fork with `message_id` ends just before the named prompt. The named prompt, its turn, and everything after it stay out of the fork, which leaves the fork ready to receive an edited version of that prompt. acp-stack requires this cut of every adapter it forks at a message id.
- Child history: the child's durable record opens with the part of the parent's conversation the fork holds, written with the child row in one transaction.
    - `GET /v1/sessions/{id}/events` on the child replays the parent's conversation rows up to the fork point in the parent's log order, numbered from `seq` 1 in the child's log, followed by the child's own `session.forked` row. The parent's lifecycle rows stay with the parent.
    - The child's `metadata_json.fork.inherited_event_seq` is the `seq` of its last inherited row, `0` when none. The response's `event_seq` also counts the child's own rows after it.
    - The child's prompt rows include the parent's prompts up to the fork point, with their message ids. On an adapter declaring `fork_keeps_cursors` they keep their session cursors and acknowledgement, and on an adapter with a declared fork-point dialect they keep their acknowledgement, so the child can itself be forked at an inherited `message_id`; on any other adapter they are unacknowledged.
    - See [Fork Inheritance](../state-logging.md#fork-inheritance) for which rows are carried and how they are keyed.
- `message_id` is always an acp-stack prompt message id from the parent session, acknowledged by the agent. When the parent is itself a fork, its inherited prompts qualify too. acp-stack translates it into the fork point the running adapter reads:
    - A prompt with a recorded session cursor, announced by the agent or returned on its `session/prompt` response, is sent as the standard `cursorId`. When the agent rejects the cursor, the fork is retried once at the dialect's point below.
    - Otherwise, adapters declared `fork_point = "jetbrains-air"` in the agent catalog receive `_meta.jetbrains.air.fork`, which they resolve inclusively. They are handed the agent message id anchoring the turn before the named prompt, so the cut lands in the same place.
    - With neither, the fork is refused with `400 request.invalid_param`.
- Naming the first prompt of a session is refused with `400 request.invalid_param` on an adapter that resolves the fork point inclusively: there is no preceding turn to keep, and a fork of nothing is a new session (`POST /v1/sessions`).

### `POST /v1/sessions/{id}/prompt`

- Tier: `session`
- Request: asynchronous. Body is `{ "prompt": "text" }` or `{ "prompt": [ <ACP content block>, … ] }` (camelCase ACP content blocks). Takes `target_id` (alias `target`) in the query.
    - A bare string becomes one text block.
    - `null`, an empty array, and any other JSON type are rejected.
- Response: a prompt id.
- Errors:
    - `400 prompt.unsupported_modality` is returned for a media-bearing prompt with confidently unsupported image, audio, or video input for the selected target model.
    - `409 session.prompt_in_flight` is returned when the session already has a prompt the runtime is still driving. Retryable once that turn settles or is cancelled.
    - `501 session.reattach_unsupported` is returned when the running agent has not opened this session and advertises neither `session/resume` nor `session/load`.
    - `502 agent.request_failed` is returned when the agent rejected the `session/resume` or `session/load` the re-attach sent. No prompt row is created.
- Notes:
    - Clients can poll the prompt status endpoint or subscribe to `sessions.{id}` over WebSocket.
    - One session carries one turn at a time. A submission that arrives while the previous prompt is live is refused without creating a row, and never dispatched to the agent.
    - A prompt for a session the running agent has not opened re-attaches it first, through `session/resume` when the agent advertises `sessionCapabilities.resume` and `session/load` when it advertises `loadSession`. The re-attach uses the stored session cwd and the admin-configured MCP servers, appends the matching `session.resumed` or `session.loaded` event, and promotes the row to `active` before the turn is dispatched.
    - Prompting an `available` session promotes it back to `active` before dispatch; only `closed` sessions refuse prompts.
    - Before a prompt row is created, media-bearing prompts are checked against the selected target model's known input modalities from `models.dev`. Unknown models, unavailable catalog data, PDFs, and generic files are allowed through.

#### Prompt-Path Error Codes

Terminal prompt failures surface through the prompt row's `error_code` and through the matching session-scoped event:

| `error_code`           | HTTP status | Description                                                                            |
| ---------------------- | ----------- | -------------------------------------------------------------------------------------- |
| `agent.inference_5xx`  | 502         | Upstream inference endpoint returned 5xx (or the 529-overloaded variant)               |
| `agent.inference_4xx`  | 424         | Upstream inference endpoint returned 4xx (rate limit, malformed request)               |
| `agent.request_failed` | 502         | Agent rejected the ACP request for a non-inference reason                              |
| `prompt.stalled`       | n/a         | Sweeper-written code on rows it flipped to `stalled`; not surfaced as an HTTP response |

The `agent.inference_*` codes carry a sanitized public message of the form `"inference endpoint returned <status_code> (<reason_category>)"`, where `reason_category` is drawn from a fixed static enum. No URLs, request/response bodies, headers, or secret material reach the API response or the persisted prompt row. See [state-logging.md](../state-logging.md) for the full taxonomy and event shapes.

### `GET /v1/sessions/{id}/commands`

- Tier: `session`
- Request: none.
- Response: `{ available_commands, updated_at }`, giving the slash-command list the agent last advertised over ACP `available_commands_update`, and when the stored list last changed.
    - Entries are `{ name, description, input_hint? }`, names without a leading slash.
    - Both are empty/`null` when nothing has been advertised.

### `POST /v1/sessions/{id}/commands`

- Tier: `session`
- Request: `{ "command": "name", "args": "optional string" }`. A leading `/` on `command` is stripped.
- Response: the prompt-submit shape plus an advisory `advertised` boolean.
    - `false` means the command was absent from the stored list (the agent may ignore it).
    - The field is omitted when no list was ever advertised.
- Errors: `409 session.prompt_in_flight` is returned when the session already has a live prompt, as on the prompt route.
- Notes: runs an agent slash command as a prompt. Submits the composed `/name args` text through the normal prompt pipeline. The submission is never blocked on the list, which can be stale and does not bound what the agent accepts.

### `GET /v1/sessions/{id}/config-options`

- Tier: `session`
- Request: none.
- Response: `{ config_options, updated_at }`, the session's ACP config options as last observed.
    - Seeded from `session/new` at create, refreshed by `session/set_config_option` responses and `config_option_update` notifications. Empty/`null` for sessions created before any snapshot existed.
    - Each entry is `{ id, name, description?, category?, type: "select"|"boolean", current_value, options? }`.
    - `category` is the ACP category verbatim (including `model_config`, `_`-prefixed customs, and future reserved values; absent when the agent advertised none).
    - `current_value` is a string for selects and a boolean for booleans. `options` lists select choices `{ value, name, description?, group? }` flattened across groups in advertised order, and a grouped choice carries its group as `group: { id, name }`.
    - Option kinds this runtime cannot encode are omitted.

### `POST /v1/sessions/{id}/config-options`

- Tier: `session`
- Request: `{ "config_id", "value" }` (string for selects, boolean for booleans).
- Response: the refreshed config-option list, or the stored snapshot when the agent responded with an empty list.
- Errors: `400 request.invalid_param` is returned for a `config_id` or value the stored snapshot does not carry. Retryable. The check is skipped while the snapshot is empty, letting the agent arbitrate.
- Notes:
    - Sets one session config option. Forwards `session/set_config_option` to the live agent and rewrites the stored snapshot from the refreshed list in the response.
    - An agent responding with an empty list leaves the snapshot untouched; the response then serves the stored snapshot, which the agent's own `config_option_update` notification refreshes.
    - A successful set records an info-level `session.config_option_set` session event naming the `config_id`.

### `POST /v1/sessions/{id}/cancel`

- Tier: `session`
- Request: none.
- Response: standard envelope.
- Errors:
    - `502 agent.request_failed` is returned when the live prompt did not settle as `cancelled`.
    - `409 session.subagent_cancel_unavailable` is returned for a subagent session whose agent grants no `cancel` for it, or whose root the running agent has not attached or is still loading or resuming.
- Notes:
    - Cancels an in-flight prompt. ACP `session/cancel` goes out first, then the runtime waits up to 20 seconds for the live prompt row to reach a terminal status.
    - On a subagent session with a `cancel` grant, ACP `session/cancel` goes out with the subagent's id, its pending ACP permission requests are settled as `cancelled`, and the call returns without waiting. The agent's report on the subagent's work follows in `subagent.state`.
    - Any pending ACP permission request for the session is settled as `cancelled` while that wait runs, as the ACP cancellation contract requires. An agent parked on a permission it raised ends its turn once that answer arrives.
    - Success means the prompt row is already `cancelled` when the response returns.
    - A prompt that instead reaches `completed` or `errored` means the agent ended the turn on its own terms, and the call fails. The prompt row keeps whatever status the agent produced.
    - A prompt still running when the wait expires also fails the call, and the turn stays live: the row stays non-terminal, a new prompt for that session is refused with `409 session.prompt_in_flight`, and cancel can be retried.
    - Idempotent when the session has no live prompt: the notification goes out and the call succeeds.

### `DELETE /v1/sessions/{id}`

- Tier: `session`
- Request: none.
- Response: standard envelope.
- Notes:
    - Closes the agent-side session and preserves local history.
    - The runtime calls ACP `session/close` for a session the running adapter holds, marks the local row `closed`, and keeps durable events/query history. A session the adapter does not hold, a detached one among them, closes locally.
    - The session's subagent sessions close with it, and their pending ACP permission requests are settled as `cancelled`.
    - Permanent deletion is deferred until product semantics are defined.

### `POST /v1/sessions/{id}/detach`

- Tier: `session`
- Request: none. Query: optional `target_id`, as cancel and close take.
- Response: the session row, with `status: "available"`.
- Errors: `404 session.not_found` for an unknown id, `409 session.closed` for a closed row and `409 session.subagent_restricted` for a subagent session, as the other session writes answer them; `501 session.reattach_unsupported` for a session the running adapter holds but could not re-attach, advertising neither `session/resume` nor `session/load`, which stays attached.
- Notes:
    - Releases the agent-side session and keeps it resumable. The runtime calls ACP `session/close` as `DELETE /v1/sessions/{id}` does, settles the session's live prompt as `cancelled`, settles the pending ACP permission requests of the session and its subagents as `cancelled`, and marks the row `available`.
    - Subagent sessions keep their rows and lose their live state and cancel grants.
    - A session the running adapter has not attached, or any session while the Agent is stopped, sends nothing to the agent.
    - The demotion leaves `updated_at` as it is, as the idle sweep does, and a detach that changes nothing writes and records nothing.
    - The next prompt re-attaches the session through `session/resume` or `session/load` before it is dispatched.
    - An adapter that records a session only once its first turn is stored has nothing to re-attach after a detach that lands before then, and that prompt fails with the adapter's refusal.

### `POST /v1/sessions/{id}/delete`

- Tier: `session`
- Request: none. Query: optional `target_id`, and `only_blank=true` to delete the session only while it is blank (see `GET /v1/sessions`).
- Response: includes a `deleted` boolean.
- Errors: `409 session.subagent_restricted` is returned for a subagent session.
- Notes:
    - With `only_blank=true`, a session that is not blank, a subagent among them, is left untouched and answers `deleted: false`. The check and the delete hold the session as a prompt submission does, so a prompt either lands first and keeps the session or waits and finds it deleted. The Agent hears of the delete only after the check passes.
    - Hard-deletes local history at once, the session's subagent sessions included, and answers `deleted: true` whatever Agent owns the session and whether or not it runs.
    - Sends ACP `session/delete` to the owning Agent at once when it is running and otherwise when it next runs, up to three attempts.
    - The deletion leaves a tombstone per deleted session: `GET /v1/sessions/-/changes` reports it with `deleted: true`, and the other per-session routes answer the id with `410 session.deleted`.
    - Tombstones are pruned 30 days after the deletion. The id then answers `404 session.not_found`, and the feed's `pruned_through` tells a reader further behind than that to re-read from `0`.
    - Idempotent: an unknown or already-deleted id returns success with `deleted: false` and never dials the agent.

### `GET /v1/sessions/{id}/prompts/{prompt_id}`

- Tier: `session`
- Request: none.
- Response: prompt status.
- Notes:
    - Prompt status values are `pending`, `running`, `completed`, `errored`, `cancelled`, and `stalled`.
    - `stalled` is reached only when the stale-prompt sweeper observes no ACP `session/update` activity for longer than `[prompts].stale_threshold`, or `[prompts].tool_call_stale_threshold` while the turn has an open tool call.
    - A `stalled` prompt never transitions back to `running`. When the turn's ACP call later returns, its result replaces `stalled` with `completed`, `errored`, or `cancelled`, and a `prompt.stall_resolved` session event records the change.
    - See [runtime.md](../runtime.md) for the sweeper contract.

### `GET /v1/sessions/{id}/events`

- Tier: `session`
- Request: pages forward in log order from one of two cursors.
    - `after=<event_id>` resumes after the named event.
    - `after_seq=<seq>` resumes after a log position; `0` reads from the start.
    - Passing both returns `400 request.invalid_param`.
    - `limit` defaults to 100; values above 10,000 are clamped, not rejected. A session's log holds a row per streamed chunk, so its cap is ten times the other log routes'.
- Response: durable session events in `seq` order. Each event carries `seq`, its position in the session's log, contiguous from 1.
- Errors:
    - `404 session.event_cursor_unknown` is returned when `after` names an event this session does not have, or `after_seq` is past the session's newest event. A cursor stops resolving when the state database is rolled back to a checkpoint that predates it, so the client re-reads `GET /v1/sessions/{id}/snapshot` for a fresh cursor.
- Notes:
    - Both cursors are stored values, so a cursor pages the same across process restarts.
    - `seq` is assigned in the transaction that writes the event, so paging by either cursor sees every event in commit order.
    - The event id form also detects a rollback the log has since grown past: a `seq` position is reused by the next event written after the rollback, while the rolled-back event id stays unknown.
    - Used for forward catch-up after a snapshot read (`after=last_event_id`).
    - A cursor at the head returns an empty list, which means the client holds every event.

### `GET /v1/sessions/{id}/changes`

- Tier: `session`
- Request: none.
- Response: the process-local ACP file-diff snapshot, identified by `generation` plus `revision`.
    - `truncated: true` means whole tool calls were omitted by a capacity limit.
- Notes:
    - Reduces explicit ACP `type: "diff"` tool-call content into the latest tool-call snapshot.
    - A missing `oldText` is returned as `null` and represents a created file.
    - Tool-call-update content replaces the prior collection when present and otherwise leaves it intact.
    - The snapshot is bounded and process-local. It is not rebuilt from SQLite after restart.
    - Raw `session.update` event persistence and WebSocket delivery are unchanged.

### `GET /v1/sessions/{id}/snapshot`

- Tier: `session`
- Request: none.
- Response: the reconnect-bootstrap helper. Carries:
    - `session` is the full session row (id, status, agent id, cwd, title, metadata, `change_seq`, `event_seq`). The durable `status` is `active`, `available`, or `closed`, distinct from the derived `state` of the status route. `session.event_seq` is the tail cursor for `GET /v1/sessions/{id}/events?after_seq=`.
    - `in_flight_prompts` holds prompts currently in `pending` or `running`, capped at 25 (`SNAPSHOT_IN_FLIGHT_PROMPTS_CAP`). Empty when the session is idle. Each entry is the same shape returned by `GET /v1/sessions/{id}/prompts/{prompt_id}`.
    - `last_event_id` is the id of the newest persisted session event, or `null` when the session has no events. Acts as a tail cursor for forward catch-up via `GET /v1/sessions/{id}/events?after=last_event_id`.
    - `recent_events` holds the latest session events, newest-first by `seq`, capped at 50. The cap is enforced by `SNAPSHOT_RECENT_EVENTS_LIMIT` in `src/api/routes/sessions/events.rs` and is sized to cover one prompt-turn's worth of updates without bloating the response.
    - `available_commands` is the agent's last advertised slash-command list, same entry shape as `GET /v1/sessions/{id}/commands`. Empty when nothing has been advertised; may be stale until the agent re-advertises.
- Notes:
    - Reconnect flow: `GET snapshot` once to recover state, subscribe to `sessions.{id}` over WebSocket, then `GET events?after=last_event_id` to catch up on events that landed between the snapshot read and the WebSocket subscribe.
    - For deeper history (older than the 50-event snapshot window), additional pagination is not currently exposed. Older events are reachable only through the durable logs endpoints.

## Workspace Files

Workspace routes are session-tier. Paths are workspace-relative, and `GET /v1/files/download` also takes an absolute path as described below. The runtime rejects other absolute paths, NUL bytes, `..` traversal, symlink escapes, reads and writes above `workspace.max_file_bytes`, and uploads above `workspace.max_upload_bytes`. Symlinks that resolve inside the root are followed: a write through one replaces the file it leads to and keeps the link.

### `GET /v1/workspace`

- Tier: `session`
- Request: none.
- Response: `{ "root", "uploads_path", "default_shell", "max_file_bytes", "max_upload_bytes" }`. `uploads_path` is `workspace.uploads` relative to the root, and `max_upload_bytes` is the effective per-file upload cap.

### `GET /v1/files?path=...`

- Tier: `session`
- Request: `path` query parameter.
- Response: directory entries. Each entry carries a `kind` of `file`, `directory`, `symlink`, or `other`.

### `GET /v1/files/content?path=...`

- Tier: `session`
- Request: `path` query parameter.
- Response: `{ ..., "encoding" }` with `encoding` of `utf8` or `base64`. Reads a file as UTF-8 or base64.

### `PUT /v1/files/content`

- Tier: `session`
- Request: `{ "path", "encoding", "content" }`, where `encoding` is `utf8` or `base64`.
- Response: standard envelope.
- Notes: writes a file atomically.

### `POST /v1/files/upload?path=...`

- Tier: `session`
- Request: `path` query parameter, the workspace-relative path of the file to create. The raw request body is the file's content.
- Response: `{ "path", "size", "modified" }`, where `path` is the workspace-relative path the file landed at.
- Errors:
    - A body past `workspace.max_upload_bytes` returns `413 workspace.too_large`. A request whose declared `Content-Length` passes the cap is refused before any folder or file is created.
    - A body that ends in a transport error returns `400 workspace.upload_invalid`.
    - An upload still streaming when the server begins shutdown returns `500 workspace.io_failed`.
    - A path that escapes the workspace returns `400 workspace.path_invalid` or `400 workspace.symlink_escape`.
    - A path ending in `/` returns `400 workspace.path_invalid`.
    - A file name over 248 bytes returns `400 workspace.path_invalid`, so its last numbered form still fits the filesystem's 255-byte name limit.
    - A name whose numbered forms through `(1000)` are all taken returns `409 workload_fs.already_exists`.
- Notes:
    - The body streams into a temporary file in the target folder, which is renamed into place once the body is complete. A refused, failed, or dropped request removes the temporary file.
    - Missing folders on the path are created.
    - When an entry already holds the name, the file takes the next free numbered name: `data.csv` lands as `data (2).csv`, then `data (3).csv`, and `notes` as `notes (2)`. An upload never replaces or writes through an existing entry, symlinks included.
    - The route sits outside the HTTP request size cap (`api.max_request_bytes` and `security.http.max_request_bytes`); `workspace.max_upload_bytes` is its only size limit.
    - A successful upload publishes a `workspace.upload` event with the final `path` and `size`.

### `GET /v1/files/download?path=...`

- Tier: `session`
- Request: `path` query parameter, workspace-relative or absolute. With `[workspace.sandbox].workload_user` set, an absolute path opens the file with the identity's credentials, so it reaches any regular file the identity can read outside the sandbox masks (the runtime's config and state directories, `mask_paths`, and `mask_files`). A masked location returns `404 workspace.not_found`, as a missing file does. Without one, an absolute path returns `400 workspace.path_invalid`.
- Response: streams raw file bytes. Not wrapped in the response envelope.
- Notes: `Content-Length` is the opened file's size. The stream has no size cap or total deadline and follows the reader's pace. The connection aborts mid-body if the file shrinks during the download or the server begins shutdown. A file that grows is sent up to its size at open. During shutdown, a download whose client has stopped reading is closed 10 seconds after every other in-flight request has returned its response.

### `DELETE /v1/files?path=...`

- Tier: `session`
- Request: `path` query parameter.
- Response: standard envelope.
- Notes: deletes one regular file, or one symlink as a link while its target stays.

#### Size Cap

`workspace.max_file_bytes` caps reads and writes, and `workspace.max_upload_bytes` caps uploads. Oversized files return `413 workspace.too_large`.

#### Permission Errors

A path the operation's credentials cannot open returns `403 workspace.permission_denied`. With `[workspace.sandbox].workload_user` set, those are the identity's credentials, so a link to a path the identity cannot open fails this way. A write to a file owned by another user, directly or through a link, returns `400 workspace.path_invalid`.

#### Workload Identity Errors

With `[workspace.sandbox].workload_user` set, file operations run under the identity's credentials and can also return `500` with:

- `workload_fs.timeout`: the operation exceeded its time bound.
- `workload_fs.credentials_failed`: switching to the identity's credentials failed.
- `workload_fs.executor_failed`: the worker thread running the operation failed.

## Commands

Commands are session-tier and mediated by policy.

### `POST /v1/commands`

- Tier: `session`
- Request: starts or queues a shell command. Body shape:

    ```json
    {
        "command": "rg TODO .",
        "cwd": ".",
        "env": { "NAME": "value" },
        "timeout": "10m"
    }
    ```

- Response: the command record.
- Notes:
    - Command status values are `pending`, `running`, `exited`, `failed`, and `cancelled`.
    - Command records include `last_output_event_id`, `last_output_at`, `last_output_seq`, `output_bytes`, and `last_progress_at` for reconnect and liveness checks, plus `origin` (`operator` for gateway submissions, `acp` for agent-created client terminals), `session_id` (set on `acp`-origin rows), and `terminal_id` (the ACP terminal id the row ran, set on client-terminal rows).

### `GET /v1/commands`

- Tier: `session`
- Request: optional `limit` and `terminal_id` query parameters. `terminal_id` narrows the list to the row that ran that ACP client terminal.
- Response: command records.

### `GET /v1/commands/{id}`

- Tier: `session`
- Request: none.
- Response: one command record.

### `GET /v1/commands/{id}/output`

- Tier: `session`
- Request: `limit`, `after`, and `order=asc|desc`.
- Response: `{ chunks, next_cursor }`. Each chunk is shaped as `{ event_id, created_at, command_id, stream, seq, data }`.
- Notes: returns persisted output chunks. Output is persisted up to the configured byte cap and streamed on the `commands.{id}` WebSocket topic while the command runs.

### `POST /v1/commands/{id}/cancel`

- Tier: `session`
- Request: none.
- Response: standard envelope.
- Notes: cancels a running command.

#### Command Reconnect Flow

Read `GET /v1/commands/{id}`, subscribe to `commands.{id}`, then query `/output?order=asc&after=<last-seen-event-id>` to catch chunks missed between the HTTP read and WebSocket subscribe.

## Permissions

Permission requests are created by ACP permission callbacks and by mediated commands when policy requires review.

- Composed mediated commands using shell control operators, command substitution, or process substitution require review before execution, including in `permissions.mode = "auto"`.
- Policy matching considers shell-word-normalized command words, so constructed spellings such as quoted or escaped command names can be denied or routed to review.
- Cancellation is not an HTTP operation: pending requests are cancelled internally when their owning flow ends (session close, mediated-command cancel).
- With `[permissions].acp_prompt_action = "approve"`, an agent's own request is recorded and decided approved as it arrives, with `policy` as the deciding principal. It is never pending, so it is readable through `GET /v1/permissions/{id}` and the permission log but never appears in the pending list or accepts an approve/deny call. A request offering no `allow_once` or `allow_always` option is answered with the cancelled outcome at once and records no permission row. Mediated command requests still wait for a decision.

### `GET /v1/permissions/pending`

- Tier: `session`
- Request: none.
- Response: pending requests.

### `GET /v1/permissions/{id}`

- Tier: `session`
- Request: none.
- Response: a single permission request.

### `POST /v1/permissions/{id}/approve`

- Tier: `session`
- Request: `{ "option_id": "<id>"?, "reason": "<text>"? }`.
- Response: standard envelope.
- Errors: `409 permission.invalid_transition` is returned when the request is already terminal, including approving a permission whose command has since died. Clients should treat it as "the request was already settled" (the decision event names the cause), not as a retryable error.
- Notes: for an ACP-source request, `option_id` names one of the ids in the request's `detail.options` and is forwarded to the agent as-is (not validated against that list). Omitting it selects the request's first option. A command-source request has no options.

### `POST /v1/permissions/{id}/deny`

- Tier: `session`
- Request: `{ "reason": "<text>"? }`.
- Response: standard envelope.
- Errors: `409 permission.invalid_transition` is returned when the request is already terminal.

## Dependencies

The runtime derives every package-manager command from config-declared install actions. Only install actions declared in config can be applied. These routes read `[dependencies]` from the config on disk, so an imported declaration applies without a restart. System-scope actions escalate through `sudo -n` when the daemon is non-root and passwordless sudo is available; otherwise the `installer_runs` row is recorded as `privilege_required`.

### `GET /v1/deps`

- Tier: `session`
- Request: none.
- Response: declared dependency status.

### `POST /v1/deps/check`

- Tier: `session`
- Request: none.
- Response: dependency status after re-check.

### `POST /v1/deps/apply`

- Tier: `admin`
- Request: `{ "confirmation": true, "feature": "<name>"? }`.
    - `confirmation` defaults to `false`, which yields a side-effect-free preview (`applied: false`, `candidates` only, no `report`).
    - `feature` filters candidates.
- Response: a confirmed apply installs and returns `report.apply_run_id` for correlating dependency audit rows.
    - Each result's `outcome.kind` is one of `installed`, `already_present`, `privilege_required`, or `failed`.
- Errors: `409 deps.apply_in_flight` is returned when another apply is live. The error reports its `apply_run_id`; poll that run before retrying.
- Notes: runs declared install actions. Every confirmed apply records a durable run and shares one cross-process apply slot with `acps deps apply` and init applies. Repeating the request after a terminal partial failure is safe because already-installed dependencies report `already_present`.

### `GET /v1/deps/apply/runs`

- Tier: `session`
- Request: optional `limit` query parameter, default `50` and capped at `1000`.
- Response: recorded apply runs newest first. Each includes status, origin, timestamps, progress, outcome counts, liveness, retryability, log directory, and an optional error.

### `GET /v1/deps/apply/runs/latest`

- Tier: `session`
- Request: none.
- Response: the newest apply run plus its per-action `installer_runs` rows. Action metadata never includes captured log contents.
- Errors: `404 deps.apply_run_not_found` is returned when no run has been recorded.

### `GET /v1/deps/apply/runs/{apply_run_id}`

- Tier: `session`
- Request: the apply run id in the path.
- Response: the selected apply run plus its per-action `installer_runs` rows.
- Errors: `404 deps.apply_run_not_found` is returned when the id is unknown.

A `running` row is reconciled to `failed` with `error.code = "deps.apply_abandoned"` once it is abandoned: its owning process is gone, or the daemon left it running after a terminal-state write failed and clears it before the next apply. `retryable` is true for `failed` and `privilege_blocked` runs.

## Status, Logs, Metrics, And Security

### `GET /v1/status`

- Tier: `session`
- Request: none.
- Response: local status summary.
    - Carries `deps_apply_in_flight`, true while any API, CLI, synchronous-init, or detached-init dependency apply is live. It is derived from the daemon's apply lock and the PID-checked durable run. Callers preparing to restart or reconfigure should wait for it to clear; detached install children survive daemon restarts.
    - Carries a `server` object (see below).

#### Server Object And Feature Flags

`GET /v1/status` and `GET /v1/health/live` both carry a `server` object with the running version and the capabilities this build advertises:

```json
{
  "version": "0.1.9",
  "features": ["network-provider-workload-env", "agent-test-json", "sandbox-mask-files", "managed-node-runtime", "sandbox-workload-user", "sandbox-capability-drop", "sandbox-workload-termination", "workload-io-identity", "host-exec-trusted-inputs", "install-workload-reachability", "sandbox-require-network-provider", "sandbox-off-identity", "workload-io-follow-links", "sandbox-workload-env", "provider-http-proxy", "init-provider-check", "managed-secret-environment", "managed-provider-credential-set", "agent-update-components", "agent-update-archives", "init-provider-check-testflight"]
}
```

- `version` is the running release version: its git tag without the leading `v`.
- Orchestrators that gate wire calls or config writes on a capability must test membership in `features`. An absent or empty list means none of the listed capabilities are present.
- The names are a stable contract:
    - `network-provider-workload-env` covers `[extensions.<name>.workload_env]`
    - `agent-test-json` covers `acps agent test --format json`
    - `sandbox-mask-files` covers `sandbox_mask_files` on the init create body and `[workspace.sandbox].mask_files` masking
    - `managed-node-runtime` covers the runtime-installed Node.js 26 that agents, installers, and dependency install actions run on (see [runtime.md](../runtime.md#managed-node-runtime))
    - `sandbox-workload-user` covers `[workspace.sandbox].workload_user`, its separate workload home, and `sandbox_workload_user` on the init create body (see [security.md](../security.md#workload-identity))
    - `sandbox-capability-drop` covers empty effective, permitted, and bounding capability sets for a workload identity under `unshare` and `off`
    - `sandbox-workload-termination` covers stopping a workload identity's whole process tree without same-uid signals
    - `workload-io-identity` covers workload file I/O under the identity's filesystem credentials
    - `host-exec-trusted-inputs` covers probes, installs, and updates running from a runtime-owned cwd and an identity-safe `PATH` and executable chain
    - `install-workload-reachability` covers the post-install check that the Agent's binary chain is reachable and not writable by the identity
    - `sandbox-require-network-provider` covers `[workspace.sandbox].require_network_provider` and `sandbox_require_network_provider` on the init create body
    - `sandbox-off-identity` covers `off` with a workload identity: the privilege drop without namespaces or masks
    - `workload-io-follow-links` covers workload file I/O following symlinks and hard links under the I/O credentials, workspace paths contained by their resolved path, writes through a link keeping the link, and `403 workspace.permission_denied`
    - `sandbox-workload-env` covers `[workspace.sandbox].workload_env` and `workload_path_prepend` reaching the agent, ACP terminals, and mediated commands (see [security.md](../security.md#workload-environment))
    - `provider-http-proxy` covers `ACPS_PROVIDER_HTTP_PROXY` carrying provider-keyed requests through an HTTP proxy, loopback destinations excepted (see [runtime.md](../runtime.md#provider-request-proxy))
    - `init-provider-check` covers `provider_check` on the init create body, the discovery-close park it adds, and the `provider_check` signal (see [init.md](../init.md#provider-check))
    - `managed-secret-environment` covers the `secret-environment` managed-state capability and its entries reaching the agent, ACP terminals, and mediated commands (see [extensions.md](../extensions.md#capability-secret-environment))
    - `managed-provider-credential-set` covers the `provider-credential-set` managed-state kind, the active provider set it writes, and its `agent_environment` answer (see [extensions.md](../extensions.md#kind-provider-credential-set))
    - `agent-update-components` covers `components` on the `POST /v1/agent/update` body and `features` on the `GET /v1/agent/update/status` body
    - `agent-update-archives` covers `archive` on each `components` entry of the `POST /v1/agent/update` body
    - `init-provider-check-testflight` covers `provider_check_testflight` on the init create body and `agent_test` on the `provider_check` signal (see [init.md](../init.md#provider-check))

### `GET /v1/status/agent`

- Tier: `session`
- Request: none.
- Response: alias for agent status.

### `GET /v1/status/connections`

- Tier: `session`
- Request: none.
- Response: active HTTP request count.

### `GET /v1/health/live`

- Tier: `session`
- Request: none.
- Response: process liveness. Carries the `server` object described above.

### `GET /v1/health/ready`

- Tier: `session`
- Request: none.
- Response: subsystem readiness summary; `503` when degraded.
    - Returns an envelope-shaped body it builds itself (not a typed `ApiSuccess`, so it is not schema-covered), with `ok` mirroring readiness. A `503` carries `ok: false` alongside `data` and no `error` object.
    - Includes an `mcp` object for configured MCP declarations:

```json
{
  "configured_count": 1,
  "failing_count": 0,
  "servers": [
    {
      "name": "linear",
      "kind": "http",
      "ok": true
    }
  ]
}
```

    - Stdio server rows may include `command_path`. Failing rows may include `missing_secret_refs` and `reason`.
    - HTTP MCP readiness validates declaration shape and secret refs only; it does not call the remote MCP endpoint.
    - Readiness also reports orphaned agent process groups under `agent.orphaned_process_count` and `agent.orphaned_process_pids`. Any live process group from an older `agent.started` lifecycle row, excluding the currently supervised PID, degrades readiness with `agent` in `failing`.
    - Includes a `node` object for the managed Node.js runtime (see [runtime.md](../runtime.md#managed-node-runtime)):

```json
{
  "status": "ready",
  "version": "v26.10.0"
}
```

    - `status` is `unmanaged`, `pending`, `ready`, `unsupported`, or `failed`. `unsupported` and `failed` rows carry a `reason`. Only `failed` degrades readiness, with `node` in `failing`.

### `GET /v1/security/check`

- Tier: `admin`
- Request: none.
- Response: findings.
- Notes: runs the self-check and persists the run.

### `GET /v1/security/history`

- Tier: `admin`
- Request: none.
- Response: persisted self-check runs, newest-first.

### `GET /v1/security/history/{run_id}`

- Tier: `admin`
- Request: none.
- Response: a single self-check run with findings.

### `GET /v1/logs/events`

- Tier: `session`
- Request: the shared log filters plus `level`, `kind`, `source`, `session_id`, `command_id`, `permission_id`, and `category`.
- Response: durable event rows. A session-scoped row carries its `seq` in the session's log; other rows carry `seq: null`.

### `GET /v1/logs/commands`

- Tier: `session`
- Request: the shared log filters plus `status` and `terminal_id`.
- Response: command history.

### `GET /v1/logs/permissions`

- Tier: `session`
- Request: the shared log filters plus `kind`, `source`, and `permission_id`.
- Response: permission history.

### `GET /v1/logs/security`

- Tier: `session`
- Request: the shared log filters plus `category` and the per-stream cursors `auth_failures_after` and `events_after`.
- Response: security events in two streams (`auth_failures` and `events`).
- Notes:
    - `order` applies to both result streams.
    - A shared `after` is only the fallback for each per-stream cursor. The two streams page independently, so reusing one cursor for both mis-pages.
    - `category` accepts the security-category labels documented in [state-logging.md](../state-logging.md) and constrains only the `events` stream.

### `GET /v1/logs/sessions`

- Tier: `session`
- Request: the shared log filters plus `status`.
- Response: session-scoped history.

#### Shared Log Filters

Log query filters are per-route, not one shared set. All log routes accept:

- `limit` defaults to 100; values above 1000 are clamped, not rejected.
- `since`, `until`, `after`.
- `order` is `asc` or `desc`, default `desc`.
- `kind` matches by exact value or, with a trailing `.`, by dotted-namespace prefix.

### `GET /v1/metrics/summary`

- Tier: `session`
- Request: `since` and `until`, each an RFC 3339 timestamp or a duration suffix (`1h`, `30m`, `2d`). They default to 24h-ago and now.
- Response: aggregate metrics for the time window.
    - A `window` object echoing the resolved `[since, until)` bounds.
    - A `counts` object of ten totals.
    - `prompt_failures`, so operators can separate upstream inference outages from local runtime failures. Contains `total`, explicit counters for each `failure_class` (`inference_5xx`, `inference_4xx`, `agent_request`, `vm`, `sqlite`, `daemon`, `agent_process`, `stalled`), `by_class`, and inference event breakdowns by HTTP status code and reason category.
    - The `api_connections` block: `request_count`, `average_duration_ms`, `by_status` response buckets, and count maps by method, route template, key kind, event source, origin kind, country code, and region code. Any missing or empty grouping key (including an unauthenticated request's key kind) is bucketed under `unknown`. `request_count` is always present (`0` on an empty window).
- Errors: `400` is returned when `since > until`.
- Notes: the counts come from `api.request` rows written after each response is sent, and exclude `/v1/ws`, `/v1/health/*`, `/v1/status*`, `/v1/sessions/-/status`, and `/v1/sessions/-/changes` for every caller tier.

### `GET /v1/installer/runs`

- Tier: `session`
- Request: query parameters.
    - `active=true` returns only in-flight (`running`) steps, oldest first, ignoring `limit`.
    - `agent=<id>` scopes to one agent id (`deps_apply` covers dependency installs).
    - `limit` caps history rows (default 100, max 1000).
- Response: rows from the `installer_runs` table (agent installs and updates, plus `deps_apply` rows).
    - Each row carries `{ "id", "agent_id", "operation", "step", "method", "status", "started_at", "finished_at", "exit_status", "version" }`.
    - Running rows additionally carry `elapsed_seconds`, computed server-side so pollers need no clock sync with the daemon.
    - `operation` is `install` or `update`. `step` is `install`, `harness`, `adapter`, `verify` (the post-install check of the agent entry point), or `deps_apply`. `method` is `shell`, `npm`, `github`, `apt`, or `native`.
    - `status` is `running`, `ran`, `kept`, `failed`, `error`, `timeout`, `skipped`, `config_error`, `installed`, or `privilege_required`.
- Notes:
    - This is the live-progress surface for harness/adapter installs, which can run for minutes. A platform driving instance init polls `?active=true&agent=<id>` to render step-level progress while `POST /v1/agent/install` (or a switch) is in flight.
    - Step stdout/stderr previews and the on-disk log directory are never returned; logs stay on the host.
    - A row that remains `running` means the daemon died mid-step. Treat it as stale, not as progress.

## WebSocket

### `GET /v1/ws`

- Tier: `session`
- Request: WebSocket upgrade. Clients authenticate with the session key and send a `{ "type": "subscribe", "topics": [...] }` frame to subscribe. Frames of any other `type` are ignored.
- Response: the WebSocket event stream.
- Notes:
    - Topics are `logs`, `workspace`, `permissions`, `status`, `commands.{id}`, `sessions.{id}`, and `agent.lifecycle`. Frames on `sessions.{id}` carry `payload.kind`, `payload.source`, and `payload.data`, where `source` is the durable event's source column.
    - A frame for a session-scoped event, on `sessions.{id}` or `logs`, carries the event's `seq` beside its `id`.
    - The stream is live delivery, and the durable event log is its replay surface.
    - A subscriber that falls more than 1024 events behind the server's shared event channel is closed with code `1013` (Try Again Later) and reason `lagged`, and its `ws.client_disconnected` event records `reason: "lagged"`. The client reconnects and reads what it missed from the durable log after its last-seen event id or `seq`.

### `GET /v1/ws/connections`

- Tier: `session`
- Request: none.
- Response: active connections without raw secrets.

### `GET /v1/ws/sessions`

- Tier: `session`
- Request: none.
- Response: session-topic subscriptions.

### `POST /v1/ws/connections/disconnect`

- Tier: `admin`
- Request: `{ "connection_ids": [...], "reason": "<text>"? }`.
- Response: standard envelope.
- Notes: disconnects the listed connections. The optional `reason` is recorded on the resulting `ws.client_disconnected` event as `operator_reason` (present only when supplied); the event's `reason` stays the machine cause `operator_disconnect`.

### `POST /v1/ws/sessions/disconnect`

- Tier: `admin`
- Request: `{ "session_ids": [...], "reason": "<text>"? }`.
- Response: standard envelope.
- Notes: disconnects subscribers to the listed sessions. Same `reason`/`operator_reason` semantics as the connections disconnect route.
