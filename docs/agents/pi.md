# Pi Agent

Pi Agent reaches ACP through the `pi-acp` adapter, which `acp-stack` installs and launches. The adapter drives Pi in RPC mode and brings its own MCP client.

## Setup

```sh
acps init --agent pi
acps secrets set <provider-api-key-ref>
acps agent set --provider <provider-id> --model <pi-model-id>
```

Agent config shape:

```toml
[agent]
id = "pi"
command = "pi-acp"
args = []
cwd = "/workspace"
env = ["<provider-api-key-ref>"]
restart = "on-crash"
```

Provider credentials are injected through `[agent].env`. Provider ids and default secret refs are summarized in [../specs/agents/api_key.md](../specs/agents/api_key.md).

`acps agent set` writes the selected model into Pi's agent settings. Pi keeps Cloudflare model values in Pi's native form. Custom providers are supported when the required base URL, API family, model, and secret ref are supplied explicitly.

### Install

The adapter and the harness install from separate sources.

- Harness: the upstream `pi.dev` installer, with npm and GitHub Release fallbacks. The installer runs on the [managed Node.js runtime](../specs/runtime.md#managed-node-runtime).
- Adapter: a Node script from the latest `atrium-cloud/pi-acp` GitHub Release (`pi-acp.zip`), run by the managed Node.js; `acps agent update` re-runs the recipe.

### Launch

The adapter bundle carries no Pi, so the bridge names the managed `pi` through the process-only `PI_ACP_PI_BIN` before launching `pi-acp`.

A provider row with several endpoints on one key, such as OpenCode's `opencode` and `opencode-go`, makes each endpoint its own Pi provider. Each Agent start the server runs probes every endpoint of every active provider's row with that row's key, one keyed `GET` of its model listing each, all concurrently and bounded at 5 seconds, and reuses an answer younger than 5 minutes. An answer counts only for the key reference (`api_key_ref` for the default slot's provider, else the default env var name) it was earned with. An empty list, 401 or 403 marks the endpoint unavailable; a listing with models clears the mark.

While another endpoint of its own row lists models, the bridge names each unavailable endpoint in the process-only `PI_ACP_HIDE_PROVIDERS`, and `pi-acp` leaves their models out of the session's model list. The endpoint the configured model or subagent model runs on stays listed. A default slot with no model that names the row runs on the row's preferred endpoint (`opencode-go` on OpenCode's) while its keyed listing returns models, else on the row's first endpoint not hidden: Pi's `defaultProvider` names that endpoint and `defaultModel` the first model the endpoint's keyed listing returned. Pi starts on that pair when it knows the model; without such a listing, or for a model Pi lacks, Pi starts on its built-in default for a provider it holds a key for. Every launch, a crash respawn included, rewrites Pi's settings right before it computes the hide list, so both come from the same verdicts unless that rewrite fails, which the launch logs and runs through; a credential apply leaves the settings of a running adapter alone.

The bridge also sets the process-only `PI_ACP_PROVIDER_MODELS` to a compact JSON object of Pi provider ids, each mapped to the model ids its endpoint's keyed listing returned for the row's key, with keys and ids sorted, for example `{"opencode-go":["deepseek-v4.1-flash","glm-5.2"]}`. The same listings always give the same bytes. An endpoint is listed exactly when the hide list counts it usable: it has such a listing and is not marked unavailable, and a later failed listing keeps the earlier one. The variable is unset when no endpoint qualifies. `pi-acp` advertises only the listed models for each provider the object names, plus the session's current model. Declaring `PI_ACP_PI_BIN`, `PI_ACP_HIDE_PROVIDERS` or `PI_ACP_PROVIDER_MODELS` in `[agent].env` is rejected.

A `pi-acp` that advertises the [launch env extension](../specs/acp/acp-bridge.md#launch-env-local-extension) takes a new provider set without an Agent restart: the apply probes the endpoints, the bridge sends the set's provider variables, the provider variables it leaves out and the hide list, and once the adapter answers Pi's settings are rewritten from the same verdicts; every Pi launch after that uses them. `PI_ACP_PROVIDER_MODELS` rides among the variables to set, or among those to unset when no endpoint lists models.

## Cloudflare Providers

Cloudflare providers require companion env refs alongside the main API key. The base `companion_env_vars` list per provider lives in [../../data/env_vars.toml](../../data/env_vars.toml), with per-provider overrides in [../../data/providers.toml](../../data/providers.toml).

Note: Pi uses `CLOUDFLARE_API_KEY` for `cloudflare-ai-gateway`; OpenCode uses `CLOUDFLARE_API_TOKEN`.

## MCP

The adapter advertises `mcpCapabilities.http` and `mcpCapabilities.sse` at initialize, so `acp-stack` composes the configured MCP servers (stdio, streamable HTTP, SSE) into every Pi session. The adapter's own Pi extension connects them and registers their tools as `mcp__<server>__<tool>`; every MCP tool call goes through the permission gate.

## Modes and effort

Pi has no session modes; `set_mode` stays off. The thinking level is exposed as the `thought_level` config option and selected with `acps agent set --effort <level>`.

## Session capabilities

The adapter advertises `loadSession` and session list, resume, load, close, delete, and fork support at initialize. A breakpoint fork names the session cursor the adapter returned on the prompt's `session/prompt` response or announced live for it, which covers a session's first prompt and the first prompt after a `session/resume`. The catalog declares `fork_keeps_cursors` for the adapter, because its cursor ids derive from Pi's entry ids, which a fork keeps, so a forked child's inherited prompts are breakpoints too. Capability-dependent operations remain gated by the live `initialize` response. See [../specs/acp/acp-bridge.md](../specs/acp/acp-bridge.md) for the generic session-resume behavior.
