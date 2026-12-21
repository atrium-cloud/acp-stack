//! Provisional ACP session helpers for model/mode/effort discovery: spawn the
//! agent, read `session/new` config options, shut it down.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    NewSessionResponse, SessionConfigOption, SessionConfigOptionValue, SessionId,
};

use crate::config::{AgentConfig, Config};
use crate::dev_gates::{
    FIXTURE_AGENT_CAPABILITIES_ENV, FIXTURE_CONFIG_OPTIONS_ENV, FIXTURE_NEW_SESSION_RESPONSE_ENV,
    fixture_path,
};
use crate::error::{Result, StackError};
use crate::runtime::agent::acp_bridge::{
    AcpBridge, AcpPermissionPolicy, AgentCapabilitiesDto, AgentSessionConfigCategory,
    AgentSessionModelSelection, KIMI_CODE_AGENT_ID, SessionEventSink, kimi_lane_for_provider_id,
    session_config_id_for_value, session_config_values, session_mode_selection_for_value,
    session_mode_values, session_model_selection_for_value, session_model_values,
};
use crate::runtime::agent::acp_codec::session_config_option_is_current;
use crate::runtime::agent::agent_headless_config::{CODEX_OPENROUTER_PROVIDER_ID, HERMES_AGENT_ID};
use crate::runtime::agent::provider_keys::{
    CLAUDE_CODE_AGENT_ID, CODEX_AGENT_ID, GOOSE_AGENT_ID, agent_provider_id_for_provider_id,
    is_claude_code_profiled_provider, models_url_for_provider_id, resolve_agent_environment,
    resolve_agent_environment_without_secrets,
};
use crate::runtime::agent::provider_model_catalog::{cached_models, probe_provider_endpoints};
use crate::secrets::SecretStore;

/// Default cap for one provisional discovery session, bounding an agent that
/// accepts initialize but then hangs.
pub const DEFAULT_MODELS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

/// One worker keeps a kept discovery agent's IO loop and stderr drained between probes.
const DISCOVERY_PROBE_WORKER_THREADS: usize = 1;

/// Bound on releasing a finished probe session, so an agent that never answers the close cannot
/// hold up the next probe.
const DISCOVERY_SESSION_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Values codex's `model_reasoning_effort` parser accepts. OpenRouter also reports `max`, which
/// codex has no variant for; pinning it would fail codex's config parse at startup.
pub const CODEX_REASONING_EFFORTS: [&str; 6] =
    ["none", "minimal", "low", "medium", "high", "xhigh"];

/// codex-acp advertises `reasoning_effort` only for codex-core's OpenAI presets, so an OpenRouter
/// model's effort is validated against the provider catalog and pinned in codex's config.toml
/// instead of set over ACP.
pub fn effort_value_is_explicit_without_discovery(agent: &AgentConfig) -> bool {
    agent.id == CODEX_AGENT_ID
        && agent.provider.as_ref().is_some_and(|provider| {
            provider.custom.is_none() && provider.id == CODEX_OPENROUTER_PROVIDER_ID
        })
}

/// Drop catalog effort values the harness cannot express.
pub fn harness_accepted_efforts(agent: &AgentConfig, efforts: Vec<String>) -> Vec<String> {
    if agent.id != CODEX_AGENT_ID {
        return efforts;
    }
    efforts
        .into_iter()
        .filter(|effort| CODEX_REASONING_EFFORTS.contains(&effort.as_str()))
        .collect()
}

/// Reasoning-effort values the provider catalog reports for the configured model, filtered to
/// what the harness accepts. Errors name the missing piece: no model, no catalog, or a model the
/// provider marks as effort-less.
pub fn catalog_effort_values(home: &Path, config: &Config) -> Result<Vec<String>> {
    let agent = &config.agent;
    let Some(provider) = agent.provider.as_ref() else {
        return Err(StackError::InvalidParam {
            field: "effort",
            reason: format!(
                "{} takes its reasoning effort from the provider catalog and has no provider configured",
                agent.name
            ),
        });
    };
    let Some(model) = configured_model_value(agent) else {
        return Err(StackError::InvalidParam {
            field: "effort",
            reason: format!(
                "{} needs a configured model before its reasoning-effort values can be resolved; select one first with `acps agent provider use <provider> --model <id>` (or `--model <id>` on init)",
                agent.name
            ),
        });
    };
    let Some(models) = cached_models(home, &provider.id) else {
        return Err(StackError::InvalidParam {
            field: "effort",
            reason: format!(
                "no `{}` model catalog is available to resolve reasoning-effort values for `{model}`",
                provider.id
            ),
        });
    };
    let efforts = models
        .into_iter()
        .find(|entry| entry.value == model)
        .map(|entry| entry.efforts)
        .unwrap_or_default();
    let efforts = harness_accepted_efforts(agent, efforts);
    if efforts.is_empty() {
        return Err(StackError::InvalidParam {
            field: "effort",
            reason: format!(
                "the `{}` catalog reports no reasoning-effort values for `{model}`",
                provider.id
            ),
        });
    }
    Ok(efforts)
}

/// Catalog counterpart of `validate_advertised_value` for the effort category.
pub fn validate_catalog_effort_value(home: &Path, config: &Config, value: &str) -> Result<()> {
    let values = catalog_effort_values(home, config)?;
    if values.iter().any(|candidate| candidate == value) {
        return Ok(());
    }
    Err(StackError::InvalidParam {
        field: "effort",
        reason: format!(
            "the provider catalog does not list `{value}` as an available reasoning effort for the configured model; catalog efforts: [{}]",
            values.join(", ")
        ),
    })
}

pub fn model_value_is_explicit_without_discovery(agent: &AgentConfig) -> bool {
    agent.id == KIMI_CODE_AGENT_ID
        || (agent.id == CLAUDE_CODE_AGENT_ID
            && agent.provider.as_ref().is_some_and(|provider| {
                provider.custom.is_some() || is_claude_code_profiled_provider(&provider.id)
            }))
        // codex-acp advertises codex-core's bundled OpenAI preset catalog
        // regardless of provider, while Codex itself accepts arbitrary model
        // strings, so the advertised list must not gate the operator's choice.
        || (agent.id == CODEX_AGENT_ID
            && agent.provider.as_ref().is_some_and(|provider| {
                provider.custom.is_some() || provider.id == CODEX_OPENROUTER_PROVIDER_ID
            }))
        // hermes-agent-acp advertises composite `provider/model` value ids built from
        // the gateway catalog, while the configured model is the bare id pinned
        // through config.yaml, so the advertised list cannot gate the choice.
        || agent.id == HERMES_AGENT_ID
        // goose reads `GOOSE_MODEL` from its own config before it can answer
        // `session/new`, so no provisional session can produce a list to gate
        // the choice; the model comes from the provider catalog or verbatim.
        || agent.id == GOOSE_AGENT_ID
}

/// Whether the configured model reaches the harness only through its on-disk config, making a
/// `session/set_config_option` model set redundant at best. goose is the exception among the
/// explicit-model harnesses: it also accepts a live model switch over ACP.
pub fn model_applies_from_disk_only(agent: &AgentConfig) -> bool {
    model_value_is_explicit_without_discovery(agent) && agent.id != GOOSE_AGENT_ID
}

/// goose resolves its model from its own config while starting a session, so a provisional
/// discovery session cannot be spawned for it until a model is configured. Kimi needs one in its
/// launch environment; a lane that seeds no default leaves the operator's choice as the only
/// source.
pub fn session_new_requires_a_configured_model(agent: &AgentConfig) -> bool {
    agent.id == GOOSE_AGENT_ID
        || (agent.id == KIMI_CODE_AGENT_ID
            && agent.provider.as_ref().is_some_and(|provider| {
                provider.custom.is_none()
                    && kimi_lane_for_provider_id(Some(&provider.id))
                        .is_some_and(|lane| lane.default_model.is_none())
            }))
}

/// Configured model with session-create precedence: a root `agent.model` outranks the provider slot.
pub fn configured_model_value(agent: &AgentConfig) -> Option<&str> {
    agent
        .model
        .as_deref()
        .or_else(|| {
            agent
                .provider
                .as_ref()
                .and_then(|provider| provider.model.as_deref())
        })
        .filter(|model| !model.trim().is_empty())
}

/// True when a discovery spawn would reach an agent that cannot answer `session/new` yet. goose
/// reads the model from its provisioned config, which carries the provider slot only, so a root
/// `agent.model` does not unblock it; Kimi's launch env reads the root slot first, so it does.
pub fn discovery_is_blocked_without_a_model(agent: &AgentConfig) -> bool {
    if !session_new_requires_a_configured_model(agent) {
        return false;
    }
    if agent.id == KIMI_CODE_AGENT_ID {
        return configured_model_value(agent).is_none();
    }
    agent
        .provider
        .as_ref()
        .and_then(|provider| provider.model.as_deref())
        .is_none_or(|model| model.trim().is_empty())
}

fn missing_model_for_discovery_error(agent: &AgentConfig) -> StackError {
    StackError::InvalidParam {
        field: "model",
        reason: format!(
            "{} resolves its model while starting a session, so its modes and reasoning-effort values cannot be discovered before one is configured; select a model first (`--model <id>` on init, or `acps agent provider use <provider> --model <id>`)",
            agent.name
        ),
    }
}

/// Model values the provider catalog reports, for agents whose model list cannot come from a
/// provisional ACP session. Errors name the missing piece: no provider, a custom provider, a
/// provider that publishes no listing endpoint, or no cached catalog.
pub fn catalog_model_values(home: &Path, config: &Config) -> Result<Vec<String>> {
    let agent = &config.agent;
    let Some(provider) = agent.provider.as_ref() else {
        return Err(StackError::InvalidParam {
            field: "model",
            reason: format!(
                "{} takes its model list from the provider catalog and has no provider configured",
                agent.name
            ),
        });
    };
    if provider.custom.is_some() {
        return Err(StackError::InvalidParam {
            field: "model",
            reason: format!(
                "custom provider `{}` publishes no model catalog; pass the model id explicitly",
                provider.id
            ),
        });
    }
    if models_url_for_provider_id(&provider.id).is_none() {
        return Err(StackError::InvalidParam {
            field: "model",
            reason: format!(
                "provider `{}` publishes no model listing endpoint; pass the model id explicitly",
                provider.id
            ),
        });
    }
    let Some(models) = cached_models(home, &provider.id) else {
        return Err(StackError::InvalidParam {
            field: "model",
            reason: format!("no `{}` model catalog is available", provider.id),
        });
    };
    Ok(models.into_iter().map(|model| model.value).collect())
}

/// Spawn the configured agent, open one provisional ACP session, and return its
/// `session/new` response. `model` is applied in the probe session so the
/// advertised per-model options describe that model rather than the harness's
/// boot model; pass `configured_model_value(&config.agent)` when the caller has
/// no more specific choice. `probe_endpoints` runs the endpoint probe first; a serve process
/// passes true, and a CLI process passes false and does not probe.
pub fn fetch_session_config(
    home: &Path,
    config: &Config,
    model: Option<&str>,
    probe_endpoints: bool,
) -> Result<DiscoveredSessionConfig> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| StackError::ServeIo { source })?;
    let timeout = DEFAULT_MODELS_DISCOVERY_TIMEOUT;
    runtime.block_on(discover_session_config(
        home,
        config,
        model,
        timeout,
        probe_endpoints,
    ))
}

/// What one provisional discovery session advertised. The two option sets are kept apart because
/// they answer different questions: `session/new` lists every model the agent offers, while the
/// set response describes the applied model and may carry only the options the change touched.
#[derive(Debug)]
pub struct DiscoveredSessionConfig {
    /// The `session/new` response, before any model was applied.
    pub response: NewSessionResponse,
    /// Options returned by the model `session/set_config_option`. Absent when no model was
    /// applied, when the harness reads its pin from disk, or when the adapter answered empty.
    pub refreshed_options: Option<Vec<SessionConfigOption>>,
}

impl DiscoveredSessionConfig {
    /// The advertisement describing the applied model. Post-set options are overlaid onto the
    /// `session/new` set by option id rather than replacing it: adapters may answer a set with
    /// only the options the change touched, and dropping the rest would lose the model option and
    /// every untouched custom. Per-model values, reasoning effort above all, must be read here.
    pub fn applied(&self) -> NewSessionResponse {
        let Some(refreshed) = self.refreshed_options.as_ref() else {
            return self.response.clone();
        };
        let mut applied = self.response.clone();
        let mut options = applied.config_options.clone().unwrap_or_default();
        for option in refreshed {
            match options
                .iter_mut()
                .find(|existing| existing.id.0 == option.id.0)
            {
                Some(existing) => *existing = option.clone(),
                None => options.push(option.clone()),
            }
        }
        applied.config_options = Some(options);
        applied
    }
}

/// Async variant used by the HTTP API, which runs in a serve process and so probes the provider's
/// endpoints first. Timeout, request errors, and success all flow through
/// `AcpBridge::terminate_probe` so the provisional child is reaped before the call returns.
pub async fn fetch_session_config_with_timeout(
    home: &Path,
    config: &Config,
    model: Option<&str>,
    timeout_duration: Duration,
) -> Result<DiscoveredSessionConfig> {
    discover_session_config(home, config, model, timeout_duration, true).await
}

async fn discover_session_config(
    home: &Path,
    config: &Config,
    model: Option<&str>,
    timeout_duration: Duration,
    probe_endpoints: bool,
) -> Result<DiscoveredSessionConfig> {
    if let Some(fixture) = fixture_session_config() {
        return fixture;
    }
    // Fail before the spawn rather than after the harness rejects `session/new`
    // for a reason only it can name.
    if discovery_is_blocked_without_a_model(&config.agent) {
        return Err(missing_model_for_discovery_error(&config.agent));
    }
    let env = resolve_agent_env(home, config)?;
    let (bridge, cwd) = spawn_discovery_agent(home, config, env, probe_endpoints).await?;
    let discovery = probe_session(&bridge, cwd, &config.agent, model, timeout_duration).await;
    let shutdown = bridge.terminate_probe().await;
    match (discovery, shutdown) {
        (Ok(response), Ok(_)) => Ok(response),
        (Err(err), Ok(_)) => Err(err),
        (Ok(_), Err(err)) => Err(err),
        (Err(discovery_err), Err(teardown_err)) => Err(StackError::AgentInitializeFailed {
            reason: format!(
                "model discovery failed: {discovery_err}; probe teardown also failed: {teardown_err}"
            ),
        }),
    }
}

/// One discovery agent process kept for a whole discovery phase, so a model change probes a new
/// session in the running process instead of spawning the agent cold again. The process is
/// replaced when anything it was launched with changes, and dropping the probe terminates it.
pub struct DiscoveryProbe {
    runtime: Option<tokio::runtime::Runtime>,
    live: Option<LiveDiscoveryAgent>,
}

struct LiveDiscoveryAgent {
    bridge: AcpBridge,
    launch: DiscoveryLaunch,
    cwd: PathBuf,
    /// The configured model when the process started, which its new sessions boot on.
    boot_model: Option<String>,
    /// The previous probe's session, released before the next one opens.
    last_session: Option<SessionId>,
}

impl LiveDiscoveryAgent {
    async fn probe(
        &mut self,
        agent: &AgentConfig,
        model: Option<&str>,
    ) -> Result<DiscoveredSessionConfig> {
        if let Some(session_id) = self.last_session.take() {
            self.release_session(session_id).await;
        }
        let discovered = probe_session(
            &self.bridge,
            self.cwd.clone(),
            agent,
            model,
            DEFAULT_MODELS_DISCOVERY_TIMEOUT,
        )
        .await?;
        self.last_session = Some(discovered.response.session_id.clone());
        Ok(discovered)
    }

    /// Close, else delete, a finished probe session the agent can release. Best-effort: a failure
    /// is logged and the next probe opens its session regardless.
    async fn release_session(&self, session_id: SessionId) {
        let capabilities = self.bridge.capabilities();
        let close = capabilities.supports_close_session();
        if !close && !capabilities.supports_delete_session() {
            return;
        }
        let release = async {
            if close {
                self.bridge.close_session(session_id).await
            } else {
                self.bridge.delete_session(session_id).await
            }
        };
        let reason = match tokio::time::timeout(DISCOVERY_SESSION_RELEASE_TIMEOUT, release).await {
            Ok(Ok(())) => return,
            Ok(Err(error)) => crate::error::report(&error),
            Err(_) => format!("no answer within {DISCOVERY_SESSION_RELEASE_TIMEOUT:?}"),
        };
        tracing::warn!(
            agent = %self.launch.config.agent.id,
            %reason,
            "discovery could not release its previous probe session"
        );
    }

    /// Whether a probe's answer describes `model`: the session booted on it, or the set returned
    /// its options. A session that booted on another model and got no options back describes
    /// only that other model. With no model requested the agent's own default is wanted, which a
    /// process started on a configured model does not boot on.
    fn describes(
        &self,
        agent: &AgentConfig,
        model: Option<&str>,
        discovered: &DiscoveredSessionConfig,
    ) -> bool {
        let Some(model) = model.filter(|model| !model.trim().is_empty()) else {
            return self.boot_model.is_none();
        };
        discovered.refreshed_options.is_some()
            || self.boot_model.as_deref() == Some(model)
            || probe_session_booted_on(agent, model, &discovered.response)
    }

    fn exited(&self) -> bool {
        self.bridge.subscribe_exit().borrow().is_some()
    }
}

/// What a discovery process was launched with. The model is left out for an agent that takes a
/// model change over ACP, since that change reaches a running process.
#[derive(PartialEq)]
struct DiscoveryLaunch {
    config: Config,
    env: HashMap<String, String>,
}

impl DiscoveryLaunch {
    fn of(config: &Config, env: &HashMap<String, String>) -> Self {
        let mut config = config.clone();
        if !model_applies_from_disk_only(&config.agent) {
            config.agent.model = None;
            if let Some(provider) = config.agent.provider.as_mut() {
                provider.model = None;
            }
        }
        Self {
            config,
            env: env.clone(),
        }
    }
}

impl Default for DiscoveryProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscoveryProbe {
    pub fn new() -> Self {
        Self {
            runtime: None,
            live: None,
        }
    }

    /// [`fetch_session_config`] against the kept process. A failed probe tears the process down,
    /// so a retry starts a fresh one.
    pub fn fetch(
        &mut self,
        home: &Path,
        config: &Config,
        model: Option<&str>,
        probe_endpoints: bool,
    ) -> Result<DiscoveredSessionConfig> {
        if let Some(fixture) = fixture_session_config() {
            return fixture;
        }
        if discovery_is_blocked_without_a_model(&config.agent) {
            return Err(missing_model_for_discovery_error(&config.agent));
        }
        let env = resolve_agent_env(home, config)?;
        let launch = DiscoveryLaunch::of(config, &env);
        let runtime = match self.runtime.take() {
            Some(runtime) => runtime,
            None => tokio::runtime::Builder::new_multi_thread()
                .worker_threads(DISCOVERY_PROBE_WORKER_THREADS)
                .enable_all()
                .build()
                .map_err(|source| StackError::ServeIo { source })?,
        };
        let runtime = self.runtime.insert(runtime);
        if let Some(mut live) = self
            .live
            .take_if(|live| live.launch == launch && !live.exited())
        {
            match runtime.block_on(live.probe(&config.agent, model)) {
                Ok(discovered) if live.describes(&config.agent, model, &discovered) => {
                    self.live = Some(live);
                    return Ok(discovered);
                }
                Ok(_) => terminate_discovery_agent(runtime, live),
                Err(error) => {
                    terminate_discovery_agent(runtime, live);
                    return Err(error);
                }
            }
        }
        if let Some(outdated) = self.live.take() {
            terminate_discovery_agent(runtime, outdated);
        }
        let (bridge, cwd) =
            runtime.block_on(spawn_discovery_agent(home, config, env, probe_endpoints))?;
        let mut live = LiveDiscoveryAgent {
            bridge,
            launch,
            cwd,
            boot_model: configured_model_value(&config.agent).map(str::to_owned),
            last_session: None,
        };
        match runtime.block_on(live.probe(&config.agent, model)) {
            Ok(discovered) => {
                self.live = Some(live);
                Ok(discovered)
            }
            Err(error) => {
                terminate_discovery_agent(runtime, live);
                Err(error)
            }
        }
    }
}

impl Drop for DiscoveryProbe {
    fn drop(&mut self) {
        if let (Some(runtime), Some(live)) = (self.runtime.as_ref(), self.live.take()) {
            terminate_discovery_agent(runtime, live);
        }
    }
}

fn terminate_discovery_agent(runtime: &tokio::runtime::Runtime, live: LiveDiscoveryAgent) {
    if let Err(error) = runtime.block_on(live.bridge.terminate_probe()) {
        tracing::warn!(
            agent = %live.launch.config.agent.id,
            error = %crate::error::report(&error),
            "discovery agent teardown failed"
        );
    }
}

fn fixture_session_config() -> Option<Result<DiscoveredSessionConfig>> {
    if let Some(path) = fixture_path(FIXTURE_CONFIG_OPTIONS_ENV) {
        return Some(fixture_config_options(path));
    }
    let path = fixture_path(FIXTURE_NEW_SESSION_RESPONSE_ENV)?;
    Some(fixture_new_session_response(path))
}

fn fixture_config_options(path: PathBuf) -> Result<DiscoveredSessionConfig> {
    let body = std::fs::read_to_string(&path).map_err(|source| StackError::ConfigRead {
        path: path.clone(),
        source,
    })?;
    let options: Vec<SessionConfigOption> =
        serde_json::from_str(&body).map_err(|source| StackError::AgentConfigProvision {
            path,
            reason: format!("ACP session config options fixture is invalid: {source}"),
        })?;
    Ok(DiscoveredSessionConfig {
        response: NewSessionResponse::new("fixture").config_options(options),
        refreshed_options: None,
    })
}

fn fixture_new_session_response(path: PathBuf) -> Result<DiscoveredSessionConfig> {
    let body = std::fs::read_to_string(&path).map_err(|source| StackError::ConfigRead {
        path: path.clone(),
        source,
    })?;
    let response =
        serde_json::from_str(&body).map_err(|source| StackError::AgentConfigProvision {
            path,
            reason: format!("ACP session/new fixture is invalid: {source}"),
        })?;
    Ok(DiscoveredSessionConfig {
        response,
        refreshed_options: None,
    })
}

/// Spawn the configured agent for discovery and return it with the cwd its sessions open in.
async fn spawn_discovery_agent(
    home: &Path,
    config: &Config,
    env: HashMap<String, String>,
    probe_endpoints: bool,
) -> Result<(AcpBridge, PathBuf)> {
    if probe_endpoints {
        probe_provider_endpoints(home, &config.agent, &env).await;
    }
    let cwd = config
        .agent
        .cwd
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&config.workspace.root));
    let bridge = AcpBridge::spawn(
        home,
        &config.agent,
        env,
        cwd.clone(),
        Arc::new(NoopSink),
        AcpPermissionPolicy::Cancel,
        &crate::runtime::sandbox::SandboxProfile::resolve(&config.workspace.sandbox)?,
        &config.workspace.default_shell,
        crate::extensions::resolve_network_provider(config).as_ref(),
        None,
        None,
    )
    .await?;
    Ok((bridge, cwd))
}

/// Open one provisional session and apply `model` in it. One budget covers `session/new` and
/// the model application: the pair is a single discovery round trip, and a second timeout could
/// leave the probe running past the first one's expiry.
async fn probe_session(
    bridge: &AcpBridge,
    cwd: PathBuf,
    agent: &AgentConfig,
    model: Option<&str>,
    timeout_duration: Duration,
) -> Result<DiscoveredSessionConfig> {
    let probe = async {
        let (response, _) = bridge.new_session(cwd, Vec::new()).await?;
        let refreshed_options = apply_probe_model(bridge, agent, model, &response).await;
        Ok(DiscoveredSessionConfig {
            response,
            refreshed_options,
        })
    };
    match tokio::time::timeout(timeout_duration, probe).await {
        Ok(result) => result,
        Err(_) => Err(StackError::AgentInitializeFailed {
            reason: format!("model discovery exceeded the {timeout_duration:?} timeout"),
        }),
    }
}

/// Select `model` in the probe session, mirroring the session-create order, so the refreshed
/// advertisement describes that model. Adapters list reasoning-effort values per model, so a
/// probe that never applies one reports the harness's boot model instead of the caller's.
/// Discovery is an enrichment path, so every failure here logs and keeps the `session/new`
/// response untouched rather than failing the call.
async fn apply_probe_model(
    bridge: &AcpBridge,
    agent: &AgentConfig,
    model: Option<&str>,
    response: &NewSessionResponse,
) -> Option<Vec<SessionConfigOption>> {
    let model = model.filter(|model| !model.trim().is_empty())?;
    if model_applies_from_disk_only(agent) {
        // The harness read this pin at process start, so the set can only fail spuriously.
        tracing::debug!(
            agent = %agent.id,
            model,
            "model provisioned on disk; discovery skips session/set_config_option"
        );
        return None;
    }
    let (config_id, resolved) = match probe_model_selection(agent, model, response) {
        Ok(selection) => selection,
        Err(error) => {
            tracing::warn!(
                agent = %agent.id,
                model,
                %error,
                "discovery model probe: the agent advertises no matching model value; reading the boot model's options"
            );
            return None;
        }
    };
    if probe_model_selection_is_current(response, &config_id, &resolved) {
        // The session already booted on this model, so its options describe it already.
        return None;
    }
    let applied = match bridge
        .set_session_config_option(response.session_id.clone(), &config_id, &resolved)
        .await
    {
        Ok(applied) => applied,
        Err(error) => {
            tracing::warn!(
                agent = %agent.id,
                model = %resolved,
                %error,
                "discovery model probe: session/set_config_option failed; reading the boot model's options"
            );
            return None;
        }
    };
    // Lax adapters answer with an empty list and carry the refresh only in a notification, which
    // a probe session never reads; their `session/new` options stay the best available snapshot.
    (!applied.config_options.is_empty()).then_some(applied.config_options)
}

/// The advertised config id and value `model` selects. Adapters advertise their own provider ids,
/// so the probe resolves against the agent-native id exactly as the CLI resolution sites do: an
/// unmapped provider qualifies nothing, rather than constraining the match to a canonical id the
/// adapter never advertises.
fn probe_model_selection(
    agent: &AgentConfig,
    model: &str,
    response: &NewSessionResponse,
) -> Result<(String, String)> {
    let provider_id = agent
        .provider
        .as_ref()
        .and_then(|provider| agent_provider_id_for_provider_id(&agent.id, &provider.id));
    resolve_advertised_model_selection(response, provider_id, model)
}

fn probe_model_selection_is_current(
    response: &NewSessionResponse,
    config_id: &str,
    resolved: &str,
) -> bool {
    session_config_option_is_current(
        response.config_options.as_deref(),
        config_id,
        &SessionConfigOptionValue::value_id(resolved.to_owned()),
    )
}

/// Whether the probe session booted on `model` already.
fn probe_session_booted_on(
    agent: &AgentConfig,
    model: &str,
    response: &NewSessionResponse,
) -> bool {
    probe_model_selection(agent, model, response).is_ok_and(|(config_id, resolved)| {
        probe_model_selection_is_current(response, &config_id, &resolved)
    })
}

/// Spawn the agent for its `initialize` handshake only, capture the advertised
/// capabilities, and tear the process down without creating a session.
pub fn fetch_agent_capabilities(home: &Path, config: &Config) -> Result<AgentCapabilitiesDto> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| StackError::ServeIo { source })?;
    runtime.block_on(fetch_agent_capabilities_async(home, config))
}

/// Async variant of [`fetch_agent_capabilities`]. No extra timeout may wrap the
/// spawn: `AcpBridge::spawn` already bounds the handshake, and wrapping the
/// future here would leak the child process on expiry instead of reaping it.
pub async fn fetch_agent_capabilities_async(
    home: &Path,
    config: &Config,
) -> Result<AgentCapabilitiesDto> {
    if let Some(path) = fixture_path(FIXTURE_AGENT_CAPABILITIES_ENV) {
        let body = std::fs::read_to_string(&path).map_err(|source| StackError::ConfigRead {
            path: path.clone(),
            source,
        })?;
        return serde_json::from_str(&body).map_err(|source| StackError::AgentInitializeFailed {
            reason: format!(
                "agent capabilities fixture at {} is invalid: {source}",
                path.display()
            ),
        });
    }

    let env = resolve_agent_env(home, config)?;
    let cwd = config
        .agent
        .cwd
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&config.workspace.root));

    let bridge = AcpBridge::spawn(
        home,
        &config.agent,
        env,
        cwd,
        Arc::new(NoopSink),
        AcpPermissionPolicy::Cancel,
        &crate::runtime::sandbox::SandboxProfile::resolve(&config.workspace.sandbox)?,
        &config.workspace.default_shell,
        crate::extensions::resolve_network_provider(config).as_ref(),
        None,
        None,
    )
    .await?;
    let capabilities = bridge.capabilities().clone();
    // The handshake already succeeded, so a teardown failure is logged rather
    // than discarding a good advertisement.
    if let Err(error) = bridge.terminate_probe().await {
        tracing::warn!(%error, "capability probe teardown failed after a successful handshake");
    }
    Ok(capabilities)
}

/// Advertised string values for one category. `Model` routes through the
/// legacy-aware `session_model_values` so older agents that surface model lists
/// outside `config_options` still work.
pub fn advertised_values_for_category(
    response: &NewSessionResponse,
    category: AgentSessionConfigCategory,
) -> Result<Vec<String>> {
    match category {
        AgentSessionConfigCategory::Model => session_model_values(response),
        AgentSessionConfigCategory::Mode => session_mode_values(response),
        AgentSessionConfigCategory::Effort => {
            session_config_values(response.config_options.as_deref(), category)
        }
    }
}

/// Validate `value` against the agent's ACP-advertised values for a category.
/// Callers MUST run this before writing a model/mode/effort to disk so the
/// config never disagrees with what the harness accepts on `session/new`.
pub fn validate_advertised_value(
    response: &NewSessionResponse,
    category: AgentSessionConfigCategory,
    value: &str,
) -> Result<()> {
    match category {
        AgentSessionConfigCategory::Model => {
            session_model_selection_for_value(response, value).map(|_| ())
        }
        AgentSessionConfigCategory::Mode => {
            session_mode_selection_for_value(response, value).map(|_| ())
        }
        AgentSessionConfigCategory::Effort => {
            session_config_id_for_value(response.config_options.as_deref(), category, value)
                .map(|_| ())
        }
    }
}

pub fn resolve_advertised_model_value(
    response: &NewSessionResponse,
    provider_id: Option<&str>,
    model_id: &str,
) -> Result<String> {
    resolve_advertised_model_selection(response, provider_id, model_id).map(|(_, value)| value)
}

/// [`resolve_advertised_model_value`] paired with the id of the config option carrying the
/// resolved value. One resolution pass yields both, so applying the model needs no second lookup.
pub fn resolve_advertised_model_selection(
    response: &NewSessionResponse,
    provider_id: Option<&str>,
    model_id: &str,
) -> Result<(String, String)> {
    let values = session_model_values(response)?;
    let exact = advertised_model_config_id(response, model_id);
    if let Some(provider_id) = provider_id
        && let Some(config_id) = exact.clone()
        && advertised_model_provider_matches(model_id, provider_id)
    {
        return Ok((config_id, model_id.to_owned()));
    }
    if let Some(provider_id) = provider_id {
        let provider_qualified = format!("{provider_id}/{model_id}");
        if values.iter().any(|value| value == &provider_qualified)
            && let Some(config_id) = advertised_model_config_id(response, &provider_qualified)
        {
            return Ok((config_id, provider_qualified));
        }
    }
    let mut base_matches = values
        .iter()
        .filter(|value| advertised_model_base_matches(value, provider_id, model_id))
        .cloned()
        .collect::<Vec<_>>();
    base_matches.sort();
    base_matches.dedup();
    if base_matches.len() == 1
        && let Some(config_id) = advertised_model_config_id(response, &base_matches[0])
    {
        return Ok((config_id, base_matches.remove(0)));
    }
    if let Some(config_id) = exact {
        return Ok((config_id, model_id.to_owned()));
    }
    // Nothing matched; the selection lookup owns the "not advertised" error wording.
    let AgentSessionModelSelection::ConfigOption { config_id } =
        session_model_selection_for_value(response, model_id)?;
    Ok((config_id, model_id.to_owned()))
}

fn advertised_model_config_id(response: &NewSessionResponse, value: &str) -> Option<String> {
    match session_model_selection_for_value(response, value) {
        Ok(AgentSessionModelSelection::ConfigOption { config_id }) => Some(config_id),
        Err(_) => None,
    }
}

fn advertised_model_base_matches(value: &str, provider_id: Option<&str>, model_id: &str) -> bool {
    let base = value.split_once('[').map_or(value, |(base, _)| base);
    if let Some((provider, model)) = base.split_once('/') {
        return provider_id.is_none_or(|provider_id| provider == provider_id) && model == model_id;
    }
    base == model_id
}

fn advertised_model_provider(value: &str) -> Option<&str> {
    let base = value.split_once('[').map_or(value, |(base, _)| base);
    base.split_once('/').map(|(provider, _)| provider)
}

fn advertised_model_provider_matches(value: &str, provider_id: &str) -> bool {
    advertised_model_provider(value).is_some_and(|provider| provider == provider_id)
}

fn resolve_agent_env(home: &Path, config: &Config) -> Result<HashMap<String, String>> {
    if let Some(environment) = resolve_agent_environment_without_secrets(config) {
        return Ok(environment.env);
    }
    let store = SecretStore::open(home)?;
    Ok(resolve_agent_environment(config, &store)?.env)
}

struct NoopSink;

impl SessionEventSink for NoopSink {
    fn append<'a>(
        &'a self,
        _session_id: &'a str,
        _kind: &'a str,
        _payload_json: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentCustomProviderConfig, AgentProviderConfig, CustomProviderApi};

    fn agent(id: &str, provider: Option<AgentProviderConfig>) -> AgentConfig {
        AgentConfig {
            id: id.to_owned(),
            name: id.to_owned(),
            command: id.to_owned(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            expected_sha256: None,
            restart: "on-crash".to_owned(),
            mode: None,
            model: None,
            effort: None,
            config_options: Default::default(),
            harness_version: None,
            adapter: None,
            adapter_override: None,
            install: None,
            provider,
            providers: None,
            subagent: None,
            auto_update: None,
        }
    }

    fn mapped_provider(id: &str) -> Option<AgentProviderConfig> {
        Some(AgentProviderConfig {
            id: id.to_owned(),
            model: None,
            api_key_ref: None,
            custom: None,
        })
    }

    fn custom_provider() -> Option<AgentProviderConfig> {
        Some(AgentProviderConfig {
            id: "my-gateway".to_owned(),
            model: None,
            api_key_ref: None,
            custom: Some(AgentCustomProviderConfig {
                name: "My Gateway".to_owned(),
                base_url: "https://gateway.example/v1".to_owned(),
                api: CustomProviderApi::default(),
                model_name: None,
                context: 200_000,
                output_max_tokens: 64_000,
            }),
        })
    }

    #[test]
    fn codex_openrouter_and_custom_skip_discovery_validation() {
        assert!(model_value_is_explicit_without_discovery(&agent(
            "codex",
            mapped_provider("openrouter")
        )));
        assert!(model_value_is_explicit_without_discovery(&agent(
            "codex",
            custom_provider()
        )));
    }

    #[test]
    fn codex_openai_still_validates_against_advertised_models() {
        assert!(!model_value_is_explicit_without_discovery(&agent(
            "codex",
            mapped_provider("openai")
        )));
        assert!(!model_value_is_explicit_without_discovery(&agent(
            "codex", None
        )));
    }

    #[test]
    fn claude_code_profiled_and_custom_skip_discovery_validation() {
        assert!(model_value_is_explicit_without_discovery(&agent(
            "claude",
            mapped_provider("moonshotai")
        )));
        assert!(model_value_is_explicit_without_discovery(&agent(
            "claude",
            custom_provider()
        )));
    }

    #[test]
    fn hermes_skips_discovery_validation() {
        assert!(model_value_is_explicit_without_discovery(&agent(
            "hermes",
            mapped_provider("openrouter")
        )));
        assert!(model_value_is_explicit_without_discovery(&agent(
            "hermes", None
        )));
    }

    fn goose_config(provider_model: Option<&str>) -> Config {
        let mut config = crate::config::load_config_from_str(include_str!(
            "../../../tests/fixtures/valid-opencode-stack.toml"
        ))
        .expect("fixture config");
        config.agent.id = GOOSE_AGENT_ID.to_owned();
        config.agent.name = "Goose".to_owned();
        config.agent.command = "goose".to_owned();
        config.agent.provider = Some(AgentProviderConfig {
            id: "openrouter".to_owned(),
            model: provider_model.map(str::to_owned),
            api_key_ref: Some("OPENROUTER_API_KEY".to_owned()),
            custom: None,
        });
        config
    }

    /// Writes the on-disk catalog cache the way a successful fetch would.
    fn seed_provider_catalog(home: &Path, provider_id: &str, models: &[&str]) {
        let path = crate::runtime::agent::provider_model_catalog::cache_path(home);
        std::fs::create_dir_all(path.parent().expect("cache parent")).expect("create cache dir");
        let fetched_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs();
        let entries: Vec<serde_json::Value> = models
            .iter()
            .map(|value| serde_json::json!({ "value": value }))
            .collect();
        let body = serde_json::json!({
            "version": 2,
            "providers": { provider_id: { "fetched_at": fetched_at, "models": entries } }
        });
        std::fs::write(&path, body.to_string()).expect("write cache");
    }

    #[test]
    fn goose_takes_its_model_verbatim_and_still_applies_it_over_acp() {
        let goose = agent(GOOSE_AGENT_ID, mapped_provider("openrouter"));
        assert!(model_value_is_explicit_without_discovery(&goose));
        assert!(
            !model_applies_from_disk_only(&goose),
            "goose accepts a live model switch, so the ACP set must not be skipped"
        );
        assert!(model_applies_from_disk_only(&agent(
            "codex",
            mapped_provider("openrouter")
        )));
    }

    #[test]
    fn goose_discovery_is_blocked_until_a_provider_model_is_configured() {
        assert!(session_new_requires_a_configured_model(&agent(
            GOOSE_AGENT_ID,
            mapped_provider("openrouter")
        )));
        assert!(!session_new_requires_a_configured_model(&agent(
            "opencode",
            mapped_provider("openrouter")
        )));
        assert!(discovery_is_blocked_without_a_model(
            &goose_config(None).agent
        ));
        assert!(discovery_is_blocked_without_a_model(
            &goose_config(Some("  ")).agent
        ));
        assert!(!discovery_is_blocked_without_a_model(
            &goose_config(Some("openrouter/model-a")).agent
        ));
        assert!(!discovery_is_blocked_without_a_model(&agent(
            "opencode",
            mapped_provider("openrouter")
        )));
    }

    /// A Kimi row without a seeded `default_model` leaves the launch env without a model, so it
    /// gates discovery the way goose does; a row with a default does not.
    #[test]
    fn kimi_discovery_is_blocked_only_on_rows_without_a_default_model() {
        assert!(session_new_requires_a_configured_model(&agent(
            KIMI_CODE_AGENT_ID,
            mapped_provider("openrouter")
        )));
        assert!(discovery_is_blocked_without_a_model(&agent(
            KIMI_CODE_AGENT_ID,
            mapped_provider("openrouter")
        )));
        let mut root_model = agent(KIMI_CODE_AGENT_ID, mapped_provider("openrouter"));
        root_model.model = Some("moonshotai/kimi-k3".to_owned());
        assert!(
            !discovery_is_blocked_without_a_model(&root_model),
            "the launch env reads a root model, so it unblocks discovery"
        );
        assert!(!session_new_requires_a_configured_model(&agent(
            KIMI_CODE_AGENT_ID,
            mapped_provider("kimi-code")
        )));
        assert!(!session_new_requires_a_configured_model(&agent(
            KIMI_CODE_AGENT_ID,
            mapped_provider("moonshotai")
        )));
        let mut custom = agent(KIMI_CODE_AGENT_ID, mapped_provider("openrouter"));
        custom.provider.as_mut().expect("provider").custom =
            Some(crate::config::AgentCustomProviderConfig {
                name: "Custom".to_owned(),
                base_url: "https://api.custom.example/v1".to_owned(),
                api: crate::config::CustomProviderApi::default(),
                model_name: None,
                context: 131072,
                output_max_tokens: 32768,
            });
        assert!(!session_new_requires_a_configured_model(&custom));
    }

    #[test]
    fn a_discovery_session_is_refused_before_the_model_less_agent_is_spawned() {
        let home = tempfile::tempdir().expect("tempdir");

        let error = fetch_session_config(home.path(), &goose_config(None), None, false)
            .expect_err("a model-less goose must never be spawned for discovery");

        assert!(
            error
                .to_string()
                .contains("resolves its model while starting a session"),
            "{error}"
        );
    }

    #[test]
    fn catalog_model_values_come_from_the_cached_provider_catalog() {
        let home = tempfile::tempdir().expect("tempdir");
        seed_provider_catalog(
            home.path(),
            "openrouter",
            &["openrouter/model-a", "openrouter/model-b"],
        );

        let values =
            catalog_model_values(home.path(), &goose_config(None)).expect("catalog values");

        assert_eq!(values, vec!["openrouter/model-a", "openrouter/model-b"]);
    }

    #[test]
    fn catalog_model_values_name_the_missing_piece() {
        let home = tempfile::tempdir().expect("tempdir");
        let mut without_catalog = goose_config(None);
        without_catalog
            .agent
            .provider
            .as_mut()
            .expect("provider")
            .id = "openai".to_owned();

        let error = catalog_model_values(home.path(), &without_catalog)
            .expect_err("openai publishes no listing endpoint for the catalog lane");
        assert!(
            error.to_string().contains("no model listing endpoint"),
            "{error}"
        );

        let error = catalog_model_values(home.path(), &goose_config(None))
            .expect_err("an unseeded cache has no catalog");
        assert!(
            error.to_string().contains("no `openrouter` model catalog"),
            "{error}"
        );

        let mut without_provider = goose_config(None);
        without_provider.agent.provider = None;
        let error = catalog_model_values(home.path(), &without_provider)
            .expect_err("no provider, no catalog");
        assert!(
            error.to_string().contains("no provider configured"),
            "{error}"
        );

        let mut custom = goose_config(None);
        custom.agent.provider = custom_provider();
        let error = catalog_model_values(home.path(), &custom)
            .expect_err("a custom provider publishes no catalog");
        assert!(
            error
                .to_string()
                .contains("custom provider `my-gateway` publishes no model catalog"),
            "{error}"
        );
    }

    #[test]
    fn other_agents_validate_against_advertised_models() {
        assert!(!model_value_is_explicit_without_discovery(&agent(
            "opencode",
            mapped_provider("openrouter")
        )));
    }

    #[test]
    fn only_codex_openrouter_takes_effort_from_the_catalog() {
        assert!(effort_value_is_explicit_without_discovery(&agent(
            "codex",
            mapped_provider("openrouter")
        )));
        assert!(!effort_value_is_explicit_without_discovery(&agent(
            "codex",
            mapped_provider("openai")
        )));
        assert!(!effort_value_is_explicit_without_discovery(&agent(
            "codex",
            custom_provider()
        )));
        assert!(!effort_value_is_explicit_without_discovery(&agent(
            "codex", None
        )));
        assert!(!effort_value_is_explicit_without_discovery(&agent(
            "opencode",
            mapped_provider("openrouter")
        )));
    }

    #[test]
    fn codex_drops_catalog_efforts_it_cannot_parse() {
        let efforts = ["max", "xhigh", "high", "medium", "low", "minimal", "none"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(
            harness_accepted_efforts(
                &agent("codex", mapped_provider("openrouter")),
                efforts.clone()
            ),
            vec!["xhigh", "high", "medium", "low", "minimal", "none"]
        );
        assert_eq!(
            harness_accepted_efforts(
                &agent("opencode", mapped_provider("openrouter")),
                efforts.clone()
            ),
            efforts
        );
    }
}
