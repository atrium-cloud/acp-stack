use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{AgentConfig, Config};
use crate::error::{Result, StackError};

use crate::runtime::install::agent_installer::{
    FallbackChain, INSTALL_METHOD_APT, INSTALL_METHOD_NATIVE, InstallProgress, InstalledArtifact,
    ReconnectingInstallerSink, STEP_ADAPTER, STEP_HARNESS, STEP_INSTALL, begin_tracked_step,
    finalize_tracked_step, install_given_archive, install_one_with_fallback, npm_version_for_pin,
    persist_untracked_installer_row, probe_binary_version, resolve_creates,
    verify_workload_reachable,
};
use crate::runtime::install::agent_registry::{
    AdapterSpec, AptUpdate, GithubInstall, HarnessSpec, InstallSet, RegistryEntry, RegistryKind,
    github_repo_from_url,
};
use crate::runtime::install::agent_version_check::normalize_version;
use crate::runtime::install::github_release::GivenArchive;
use crate::runtime::process_runner::{
    CaptureOutcome, HostExec, join_reader_bounded, kill_process_group, run_captured,
};
use crate::state::{
    INSTALLER_METHOD_APT, INSTALLER_METHOD_GITHUB, INSTALLER_METHOD_NATIVE, INSTALLER_METHOD_NPM,
    INSTALLER_METHOD_SHELL, INSTALLER_OPERATION_UPDATE, INSTALLER_OUTPUT_CAP_BYTES,
    INSTALLER_STATUS_KEPT, InstallerRun, StateStore,
};

const UPDATE_COMMAND_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const APT_GET_PROGRAM: &str = "apt-get";
const HELP_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const NATIVE_UPDATE_COMMANDS: &[&str] = &["update", "upgrade"];
const PROBE_FAILURE_OUTPUT_TAIL_BYTES: usize = 200;
const HELP_PROBE_RETRY_DELAY: Duration = Duration::from_millis(200);
/// Longest accepted agent CLI version; release tags and npm versions are far shorter.
const MAX_AGENT_VERSION_BYTES: usize = 128;

/// Skip reason recorded when an update is requested for a non-registry
/// (escape-hatch) agent. The updater resolves and reinstalls from registry
/// metadata, so a custom agent has nothing to update; callers skip rather than
/// error so a custom agent never produces a recurring `agent.update.failed`.
pub const NON_REGISTRY_SKIP_REASON: &str =
    "agent is not a managed registry agent; auto-update is unavailable for escape-hatch installs";

/// Skip reason recorded when the agent is busy and the update never ran.
pub const AGENT_BUSY_SKIP_REASON: &str = "agent is running";

/// Skip reason recorded for a shell-only `[agent.adapter_override]` adapter
/// step. Shell recipes carry no comparable version; the operator opts into
/// re-run updates with `[agent.adapter_override.update] shell_rerun = true`.
pub const ADAPTER_OVERRIDE_SHELL_SKIP_REASON: &str = "operator adapter override installs via shell; managed update does not re-run operator shell recipes unless update.shell_rerun is set";

/// Skip reason recorded for an agent CLI step whose newest successful row is
/// `kept`. The operator chose that binary over an acp-stack install, so it is
/// unmanaged and update never installs over it.
pub const KEPT_HARNESS_SKIP_REASON: &str = "agent CLI was kept by the operator (acps init --existing-agent use-existing); managed update does not replace a kept CLI";

#[derive(Debug, Clone, Default)]
pub struct AgentUpdateOptions {
    pub force: bool,
    pub agent_running: bool,
    /// `None` updates every component to latest; a map runs only the named ones.
    pub components: Option<AgentUpdateComponents>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentUpdateComponents {
    /// The agent CLI: the `install` step of a native agent, the `harness` step of an adapter agent.
    pub harness: Option<AgentUpdateTarget>,
    pub adapter: Option<AgentUpdateTarget>,
}

#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentUpdateTarget {
    /// Absent targets the latest release; a request version wins over `[agent].harness_version`.
    pub version: Option<String>,
    /// Installs this archive as `version` instead of resolving a release; requires `version`.
    pub archive: Option<GivenArchive>,
}

/// Check a version's shape before it reaches a release URL, an npm spec, or a directory name:
/// letters, digits, `.`, `_`, `+`, and `-`, starting with a letter or digit.
pub fn validate_agent_version_value(field: &'static str, version: &str) -> Result<()> {
    let well_formed = !version.is_empty()
        && version.len() <= MAX_AGENT_VERSION_BYTES
        && version.starts_with(|character: char| character.is_ascii_alphanumeric())
        && version.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '+' | '-')
        });
    if well_formed {
        return Ok(());
    }
    Err(StackError::InvalidParam {
        field,
        reason: format!(
            "must be a release tag or package version of at most {MAX_AGENT_VERSION_BYTES} letters, digits, `.`, `_`, `+`, or `-`"
        ),
    })
}

impl AgentUpdateComponents {
    /// Refuse a malformed archive request before anything is stopped or installed.
    pub fn validate(&self) -> Result<()> {
        for (component, target) in [(STEP_HARNESS, &self.harness), (STEP_ADAPTER, &self.adapter)] {
            let Some(AgentUpdateTarget {
                version,
                archive: Some(archive),
            }) = target
            else {
                continue;
            };
            let version = version.as_deref().ok_or_else(|| StackError::InvalidParam {
                field: "version",
                reason: format!("{component}: an archive requires a version"),
            })?;
            validate_agent_version_value("version", version)?;
            archive.validate(component)?;
        }
        Ok(())
    }

    fn target(&self, step: &str) -> Option<&AgentUpdateTarget> {
        if step == STEP_ADAPTER {
            self.adapter.as_ref()
        } else {
            self.harness.as_ref()
        }
    }

    /// The archive and version given for `step`, once [`Self::validate`] has passed.
    pub(crate) fn given_archive(&self, step: &str) -> Option<(&GivenArchive, &str)> {
        let target = self.target(step)?;
        Some((target.archive.as_ref()?, target.version.as_deref()?))
    }
}

/// Why an update never ran, beside the prose `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentUpdateSkipCode {
    /// A turn or permission in flight, or a start, stop, or update underway.
    AgentBusy,
    /// A non-registry agent, which has nothing for the updater to resolve.
    NotManaged,
}

impl AgentUpdateSkipCode {
    pub fn reason(self) -> &'static str {
        match self {
            Self::AgentBusy => AGENT_BUSY_SKIP_REASON,
            Self::NotManaged => NON_REGISTRY_SKIP_REASON,
        }
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AgentUpdateReport {
    pub agent_id: String,
    pub updated: bool,
    pub skipped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_code: Option<AgentUpdateSkipCode>,
    pub steps: Vec<AgentUpdateStepReport>,
}

impl AgentUpdateReport {
    /// A no-op report for an update that never ran.
    pub fn skipped(agent_id: String, code: AgentUpdateSkipCode) -> Self {
        Self {
            agent_id,
            updated: false,
            skipped: true,
            reason: Some(code.reason().to_owned()),
            skip_code: Some(code),
            steps: Vec::new(),
        }
    }

    pub fn has_failed_steps(&self) -> bool {
        self.steps
            .iter()
            .any(|step| step.status == AgentUpdateStepStatus::Failed)
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AgentUpdateStepReport {
    #[schemars(extend("enum" = ["install", "harness", "adapter"]))]
    pub step: String,
    pub status: AgentUpdateStepStatus,
    // `shell` is reachable only for entries declaring `update.shell_rerun`;
    // every other shell-installed entry re-routes to a native plan.
    #[schemars(extend("enum" = ["npm", "github", "apt", "native", "shell", null]))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentUpdateStepStatus {
    Updated,
    UpToDate,
    Skipped,
    Failed,
}

/// Resolve the registry entry, open state, and run the update for the agent
/// configured in `config`. Shared by the auto-update timer and the manual
/// `POST /v1/agent/update` route; opens its own `StateStore` connection so
/// the install never occupies the daemon's state writer.
pub fn run_managed_agent_update(
    home: PathBuf,
    state_path: PathBuf,
    config: Config,
    options: AgentUpdateOptions,
) -> Result<AgentUpdateReport> {
    let store = StateStore::open(&state_path)?;
    store.migrate()?;
    let registry = crate::runtime::install::agent_registry::RegistryCatalog::load_with_override(
        &crate::runtime::install::operator_registry_override(&home),
    )?;
    // Skip rather than error so the auto-update loop does not record a failure
    // every cycle. A placeholder id keeps its own error so its "select a real
    // agent" signal is not masked by a generic skip.
    let entry = match registry.lookup_required(&config.agent.id) {
        Ok(entry) => entry,
        Err(StackError::AgentRegistryMissing { .. }) => {
            return Ok(AgentUpdateReport::skipped(
                config.agent.id.clone(),
                AgentUpdateSkipCode::NotManaged,
            ));
        }
        Err(error) => return Err(error),
    };
    let host = HostExec::new(&home, &config.workspace.sandbox)?;
    let dest_dir = crate::runtime::install::local_bin_dir(&home);
    let log_base = crate::state::default_installer_log_base(&home);
    update_agent_for_config(
        &config,
        entry,
        &store,
        &host,
        &dest_dir,
        Some(&log_base),
        options,
    )
}

/// Whether `targets` names a step the configured agent has. A non-registry agent
/// answers true so it keeps the updater's own not-managed skip.
pub fn selects_any_step(
    home: &Path,
    agent: &AgentConfig,
    targets: &AgentUpdateComponents,
) -> Result<bool> {
    let registry = crate::runtime::install::agent_registry::RegistryCatalog::load_with_override(
        &crate::runtime::install::operator_registry_override(home),
    )?;
    let entry = match registry.lookup_required(&agent.id) {
        Ok(entry) => entry,
        Err(StackError::AgentRegistryMissing { .. }) => return Ok(true),
        Err(error) => return Err(error),
    };
    let entry = crate::runtime::install::agent_registry::effective_registry_entry(entry, agent)?;
    Ok(!update_components(entry.as_ref(), agent, Some(targets))?.is_empty())
}

pub fn update_agent_for_config(
    config: &Config,
    entry: &RegistryEntry,
    state: &StateStore,
    host: &HostExec,
    dest_dir: &Path,
    log_base: Option<&Path>,
    options: AgentUpdateOptions,
) -> Result<AgentUpdateReport> {
    if options.agent_running {
        return Ok(AgentUpdateReport::skipped(
            config.agent.id.clone(),
            AgentUpdateSkipCode::AgentBusy,
        ));
    }

    entry.ensure_supported()?;
    crate::runtime::node_runtime::ensure_before_install(host.home());
    let entry =
        crate::runtime::install::agent_registry::effective_registry_entry(entry, &config.agent)?;
    let entry = entry.as_ref();
    let installed_rows = state.latest_successful_installer_runs_for_agent(&config.agent.id)?;
    let context = UpdateExecutionContext {
        host,
        dest_dir,
        state,
        log_base,
        force: options.force,
    };
    let mut steps = Vec::new();
    let targets = options.components.as_ref();
    for component in update_components(entry, &config.agent, targets)? {
        let installed_row = installed_rows.iter().find(|row| row.step == component.step);
        if let Some(kept) = installed_row.filter(|row| row.status == INSTALLER_STATUS_KEPT) {
            steps.push(AgentUpdateStepReport {
                step: component.step.to_owned(),
                status: AgentUpdateStepStatus::Skipped,
                method: None,
                installed: kept.version.clone(),
                latest: None,
                message: Some(KEPT_HARNESS_SKIP_REASON.to_owned()),
            });
            continue;
        }
        // Only the npm and github lanes install a chosen version; any other lane would
        // silently land on latest.
        let requested_version =
            targets.and_then(|targets| targets.target(component.step)?.version.as_deref());
        if let Some(version) = requested_version
            && component.archive.is_none()
            && component.install.version_pin_blocker().is_some()
        {
            let method = component
                .install
                .shell
                .as_ref()
                .map_or(INSTALLER_METHOD_NATIVE, |_| INSTALLER_METHOD_SHELL);
            steps.push(AgentUpdateStepReport {
                step: component.step.to_owned(),
                status: AgentUpdateStepStatus::Failed,
                method: Some(method.to_owned()),
                installed: installed_row.and_then(|row| row.version.clone()),
                latest: None,
                message: Some(format!(
                    "agent update: the {} step installs via {method}, which cannot install requested version {version}",
                    component.step
                )),
            });
            continue;
        }
        // Without this skip the plan chooser falls through to the native probe
        // and records a failed adapter step every cycle.
        if component.step == STEP_ADAPTER
            && config.agent.adapter_override.is_some()
            && component.install.npm.is_none()
            && component.install.github.is_none()
            && !component.shell_rerun
        {
            steps.push(AgentUpdateStepReport {
                step: component.step.to_owned(),
                status: AgentUpdateStepStatus::Skipped,
                method: Some(INSTALLER_METHOD_SHELL.to_owned()),
                installed: installed_row.and_then(|row| row.version.clone()),
                latest: None,
                message: Some(ADAPTER_OVERRIDE_SHELL_SKIP_REASON.to_owned()),
            });
            continue;
        }
        steps.push(update_component(
            &config.agent,
            entry,
            &component,
            installed_row,
            &context,
        )?);
    }
    let updated = steps
        .iter()
        .any(|step| step.status == AgentUpdateStepStatus::Updated);
    Ok(AgentUpdateReport {
        agent_id: config.agent.id.clone(),
        updated,
        skipped: false,
        reason: None,
        skip_code: None,
        steps,
    })
}

struct UpdateExecutionContext<'a> {
    host: &'a HostExec,
    dest_dir: &'a Path,
    state: &'a StateStore,
    log_base: Option<&'a Path>,
    force: bool,
}

fn update_component(
    agent: &AgentConfig,
    entry: &RegistryEntry,
    component: &UpdateComponent<'_>,
    installed_row: Option<&InstallerRun>,
    context: &UpdateExecutionContext<'_>,
) -> Result<AgentUpdateStepReport> {
    let plan = choose_update_plan(entry, component, installed_row)?;
    let installed = installed_row.and_then(|row| row.version.clone());
    if let Some(latest) = plan.latest.as_deref()
        && recorded_version_is_current(&plan, latest, installed_row)
        && !context.force
    {
        return Ok(AgentUpdateStepReport {
            step: component.step.to_owned(),
            status: AgentUpdateStepStatus::UpToDate,
            method: Some(plan.method.to_owned()),
            installed,
            latest: Some(latest.to_owned()),
            message: None,
        });
    }

    // Progress needs a second short-lived connection: the updater's own store
    // handle cannot cross the installer's scoped harness/adapter threads.
    let sink = ReconnectingInstallerSink::new(context.state.path().to_path_buf());
    let progress = InstallProgress {
        sink: &sink,
        agent_id: &agent.id,
        operation: INSTALLER_OPERATION_UPDATE,
        log_base: context.log_base,
    };
    // The update path has no `expected_sha256` verification step, so the step-level spawn probe
    // MUST keep running here (`pin_declared` false).
    let chain = match plan.kind {
        UpdatePlanKind::InstallSet => {
            // A shell recipe cannot honor a pin.
            let version_pin = if plan.method == INSTALLER_METHOD_SHELL {
                None
            } else {
                plan.latest.as_deref()
            };
            install_one_with_fallback(
                &agent.id,
                component.field,
                component.step,
                &plan.install,
                component.github_url,
                version_pin,
                &HashMap::new(),
                context.host,
                context.dest_dir,
                false,
                Some(&progress),
            )
        }
        UpdatePlanKind::GivenArchive {
            layout,
            archive,
            version,
        } => install_given_archive(
            &agent.id,
            component.field,
            component.step,
            &layout,
            component.github_url,
            &archive,
            &version,
            context.host,
            context.dest_dir,
            false,
            Some(&progress),
        ),
        UpdatePlanKind::Apt(apt) => FallbackChain {
            rows: vec![run_tracked_update_step(
                &progress,
                component.step,
                INSTALL_METHOD_APT,
                || run_apt_update_step(component.step, apt, context.host, context.dest_dir),
            )],
            terminal_error: None,
        },
        UpdatePlanKind::Native { command } => FallbackChain {
            rows: vec![run_tracked_update_step(
                &progress,
                component.step,
                INSTALL_METHOD_NATIVE,
                || run_native_update_step(component.step, &command, context.host, context.dest_dir),
            )],
            terminal_error: None,
        },
    };
    let mut rows = chain.rows;
    if let Some(err) = chain.terminal_error {
        persist_update_rows(&mut rows, agent, context.state, context.log_base)?;
        return Ok(AgentUpdateStepReport {
            step: component.step.to_owned(),
            status: AgentUpdateStepStatus::Failed,
            method: Some(plan.method.to_owned()),
            installed,
            latest: plan.latest,
            message: Some(err.to_string()),
        });
    }

    persist_update_rows(&mut rows, agent, context.state, context.log_base)?;
    let failed = rows.iter().find(|row| row.status != "ran");
    let message = match failed {
        Some(row) => Some(row.stderr.clone()).filter(|value| !value.is_empty()),
        None => verify_workload_reachable(context.host, &[native_probe_target(component).as_str()])
            .err()
            .map(|error| error.to_string()),
    };
    Ok(AgentUpdateStepReport {
        step: component.step.to_owned(),
        status: if failed.is_some() || message.is_some() {
            AgentUpdateStepStatus::Failed
        } else {
            AgentUpdateStepStatus::Updated
        },
        method: Some(plan.method.to_owned()),
        installed,
        latest: plan.latest,
        message,
    })
}

/// Whether the recorded row already holds the plan's `latest`. A native update's row never does
/// for a recipe rerun: the recipe also repairs what the native updater left behind.
fn recorded_version_is_current(
    plan: &UpdatePlan,
    latest: &str,
    installed_row: Option<&InstallerRun>,
) -> bool {
    let Some(row) = installed_row else {
        return false;
    };
    if plan.method == INSTALLER_METHOD_SHELL
        && row.method.as_deref() == Some(INSTALLER_METHOD_NATIVE)
    {
        return false;
    }
    row.version
        .as_deref()
        .is_some_and(|version| normalize_version(version) == normalize_version(latest))
}

fn persist_update_rows(
    rows: &mut [crate::runtime::install::agent_installer::InstallerRowDraft],
    agent: &AgentConfig,
    state: &StateStore,
    log_base: Option<&Path>,
) -> Result<()> {
    for row in rows.iter_mut() {
        persist_untracked_installer_row(
            state,
            row,
            &agent.id,
            INSTALLER_OPERATION_UPDATE,
            log_base,
        )?;
    }
    Ok(())
}

struct UpdateComponent<'a> {
    step: &'static str,
    field: &'static str,
    command_id: &'a str,
    install: &'a InstallSet,
    apt: Option<&'a AptUpdate>,
    shell_rerun: bool,
    github_url: Option<&'a str>,
    version_pin: Option<&'a str>,
    archive_layout: Option<&'a GithubInstall>,
    archive: Option<&'a GivenArchive>,
}

fn update_components<'a>(
    entry: &'a RegistryEntry,
    agent: &'a AgentConfig,
    targets: Option<&'a AgentUpdateComponents>,
) -> Result<Vec<UpdateComponent<'a>>> {
    let harness = entry
        .harness
        .as_ref()
        .ok_or_else(|| StackError::RegistryLoad {
            reason: format!("registry entry `{}` has no harness block", entry.id),
        })?;
    let mut components = Vec::new();
    if entry.kind == RegistryKind::Adapter {
        let adapter = entry
            .adapter
            .as_ref()
            .ok_or_else(|| StackError::RegistryLoad {
                reason: format!("registry entry `{}` has no adapter block", entry.id),
            })?;
        if !harness.install.is_provided_by_adapter() {
            components.push(harness_component(entry, harness, STEP_HARNESS, agent));
        }
        components.push(adapter_component(entry, adapter));
    } else {
        components.push(harness_component(entry, harness, STEP_INSTALL, agent));
    }
    if let Some(targets) = targets {
        components.retain_mut(|component| {
            let Some(target) = targets.target(component.step) else {
                return false;
            };
            if let Some(version) = target.version.as_deref() {
                component.version_pin = Some(version);
            }
            component.archive = target.archive.as_ref();
            true
        });
    }
    if let Some(component) = components
        .iter()
        .find(|component| component.archive.is_some() && component.archive_layout.is_none())
    {
        return Err(StackError::AgentArchiveUnsupported {
            agent_id: entry.id.clone(),
            step: component.step,
        });
    }
    Ok(components)
}

fn harness_component<'a>(
    entry: &'a RegistryEntry,
    harness: &'a HarnessSpec,
    step: &'static str,
    agent: &'a AgentConfig,
) -> UpdateComponent<'a> {
    UpdateComponent {
        step,
        field: "harness.update",
        command_id: &harness.id,
        install: &harness.install,
        apt: harness.update.apt.as_ref(),
        shell_rerun: harness.update.shell_rerun,
        github_url: entry.github.as_deref(),
        version_pin: agent.harness_version.as_deref(),
        archive_layout: harness.install.github.as_ref(),
        archive: None,
    }
}

fn adapter_component<'a>(
    entry: &'a RegistryEntry,
    adapter: &'a AdapterSpec,
) -> UpdateComponent<'a> {
    UpdateComponent {
        step: STEP_ADAPTER,
        field: "adapter.update",
        command_id: &adapter.id,
        install: &adapter.install,
        apt: adapter.update.apt.as_ref(),
        shell_rerun: adapter.update.shell_rerun,
        github_url: adapter.github.as_deref().or(entry.github.as_deref()),
        version_pin: None,
        archive_layout: adapter.archive_layout(),
        archive: None,
    }
}

struct UpdatePlan {
    method: &'static str,
    latest: Option<String>,
    install: InstallSet,
    kind: UpdatePlanKind,
}

enum UpdatePlanKind {
    InstallSet,
    GivenArchive {
        layout: Box<GithubInstall>,
        archive: GivenArchive,
        version: String,
    },
    Apt(AptUpdate),
    Native {
        command: String,
    },
}

fn choose_update_plan(
    entry: &RegistryEntry,
    component: &UpdateComponent<'_>,
    installed_row: Option<&InstallerRun>,
) -> Result<UpdatePlan> {
    // `update_components` pairs an archive with its layout and a version.
    if let (Some(archive), Some(layout), Some(version)) = (
        component.archive,
        component.archive_layout,
        component.version_pin,
    ) {
        return Ok(UpdatePlan {
            method: INSTALLER_METHOD_GITHUB,
            latest: Some(version.to_owned()),
            install: InstallSet::default(),
            kind: UpdatePlanKind::GivenArchive {
                layout: Box::new(layout.clone()),
                archive: archive.clone(),
                version: version.to_owned(),
            },
        });
    }
    // A version pin walks install's pinned lanes (github, then npm) and wins over
    // the recorded install method.
    if let Some(pin) = component.version_pin {
        if component.install.github.is_some() {
            return github_plan(entry, component);
        }
        if component.install.npm.is_some() {
            return npm_plan(component, Some(pin));
        }
    }
    match installed_row.and_then(|row| row.method.as_deref()) {
        Some(INSTALLER_METHOD_GITHUB) if component.install.github.is_some() => {
            return github_plan(entry, component);
        }
        Some(INSTALLER_METHOD_NPM) if component.install.npm.is_some() => {
            return npm_plan(component, None);
        }
        Some(INSTALLER_METHOD_APT) => {
            if let Some(apt) = component.apt {
                return Ok(apt_plan(apt));
            }
        }
        Some(INSTALLER_METHOD_SHELL) => {
            if let Some(plan) = shell_rerun_plan(component) {
                return Ok(plan);
            }
            return Ok(native_plan_with_command(
                component
                    .install
                    .shell
                    .as_ref()
                    .map(|shell| shell.creates.clone())
                    .unwrap_or_else(|| native_probe_target(component)),
            ));
        }
        // A declared rerun wins over an earlier native update's row.
        Some(INSTALLER_METHOD_NATIVE) => {
            return Ok(shell_rerun_plan(component).unwrap_or_else(|| native_plan(component)));
        }
        Some(_) | None => {}
    }
    if let Some(apt) = component.apt {
        return Ok(apt_plan(apt));
    }
    if component.install.npm.is_some() {
        return npm_plan(component, None);
    }
    if component.install.github.is_some() {
        return github_plan(entry, component);
    }
    if let Some(plan) = shell_rerun_plan(component) {
        return Ok(plan);
    }
    Ok(native_plan(component))
}

/// Re-running the shell install recipe is the declared update path; the plan
/// carries only the shell install so the fallback chain cannot drift to a
/// path the entry does not ship. `latest` is the declared repo's release tag
/// when there is one; a failed lookup degrades to an unconditional rerun.
fn shell_rerun_plan(component: &UpdateComponent<'_>) -> Option<UpdatePlan> {
    if !component.shell_rerun {
        return None;
    }
    let shell = component.install.shell.as_ref()?;
    let latest = component.github_url.and_then(|github_url| {
        let repo = github_repo_from_url(component.command_id, component.field, github_url);
        match repo.and_then(|repo| crate::runtime::install::github_release::latest_release_tag(&repo))
        {
            Ok(tag) => Some(tag),
            Err(error) => {
                tracing::warn!(%error, component = component.command_id, "release tag lookup failed; re-running the recipe unconditionally");
                None
            }
        }
    });
    Some(UpdatePlan {
        method: INSTALLER_METHOD_SHELL,
        latest,
        install: InstallSet {
            shell: Some(shell.clone()),
            ..InstallSet::default()
        },
        kind: UpdatePlanKind::InstallSet,
    })
}

fn apt_plan(apt: &AptUpdate) -> UpdatePlan {
    UpdatePlan {
        method: INSTALLER_METHOD_APT,
        latest: None,
        install: InstallSet::default(),
        kind: UpdatePlanKind::Apt(apt.clone()),
    }
}

fn native_plan(component: &UpdateComponent<'_>) -> UpdatePlan {
    native_plan_with_command(native_probe_target(component))
}

fn native_plan_with_command(command: String) -> UpdatePlan {
    UpdatePlan {
        method: INSTALLER_METHOD_NATIVE,
        latest: None,
        install: InstallSet::default(),
        kind: UpdatePlanKind::Native { command },
    }
}

fn npm_plan(component: &UpdateComponent<'_>, version_pin: Option<&str>) -> Result<UpdatePlan> {
    let npm = component.install.npm.as_ref().expect("checked by caller");
    let latest = match version_pin {
        Some(pin) => npm_version_for_pin(pin).to_owned(),
        None => crate::runtime::install::npm_registry::latest_version(&npm.package)?,
    };
    Ok(UpdatePlan {
        method: INSTALLER_METHOD_NPM,
        latest: Some(latest),
        install: InstallSet {
            npm: Some(npm.clone()),
            ..InstallSet::default()
        },
        kind: UpdatePlanKind::InstallSet,
    })
}

fn github_plan(entry: &RegistryEntry, component: &UpdateComponent<'_>) -> Result<UpdatePlan> {
    let github = component
        .install
        .github
        .as_ref()
        .expect("checked by caller");
    let github_url = component
        .github_url
        .ok_or_else(|| StackError::RegistryLoad {
            reason: format!(
                "agent `{}` {}.github requires github URL",
                entry.id, component.field
            ),
        })?;
    let repo = github_repo_from_url(&entry.id, "github", github_url)?;
    let latest = match component.version_pin {
        Some(pin) => pin.to_owned(),
        None => crate::runtime::install::github_release::latest_release_tag(&repo)?,
    };
    Ok(UpdatePlan {
        method: INSTALLER_METHOD_GITHUB,
        latest: Some(latest),
        install: InstallSet {
            github: Some(github.clone()),
            ..InstallSet::default()
        },
        kind: UpdatePlanKind::InstallSet,
    })
}

fn native_probe_target(component: &UpdateComponent<'_>) -> String {
    component
        .install
        .created_binary_name()
        .unwrap_or(component.command_id)
        .to_owned()
}

/// Run one apt/native update step with step-boundary progress: a `running`
/// row is inserted before the step's first spawn and finalized in place when
/// the step exits, so the active-runs API sees the update in flight. The
/// finalized draft carries `persisted_run_id`, so the caller's end-of-run
/// persistence skips re-appending it.
fn run_tracked_update_step(
    progress: &InstallProgress<'_>,
    step: &'static str,
    method: &'static str,
    run: impl FnOnce() -> crate::runtime::install::agent_installer::InstallerRowDraft,
) -> crate::runtime::install::agent_installer::InstallerRowDraft {
    let run_id = begin_tracked_step(progress, step, Some(method));
    let mut row = run();
    finalize_tracked_step(progress, run_id, &mut row);
    row
}

fn run_apt_update_step(
    step: &'static str,
    apt: AptUpdate,
    host: &HostExec,
    dest_dir: &Path,
) -> crate::runtime::install::agent_installer::InstallerRowDraft {
    let started_at = crate::runtime::install::agent_installer::current_timestamp();
    let program = match host.resolve_program(APT_GET_PROGRAM, &[dest_dir]) {
        Ok(program) => program,
        Err(error) => {
            return command_error_row(step, INSTALL_METHOD_APT, started_at, error.to_string());
        }
    };
    let args = ["install", "--only-upgrade", "-y", apt.package.as_str()];
    let context = CommandStepContext {
        host,
        dest_dir,
        timeout: UPDATE_COMMAND_TIMEOUT,
    };
    run_command_step_with_started_at(
        step,
        INSTALL_METHOD_APT,
        started_at,
        program,
        &args,
        &context,
    )
}

fn run_native_update_step(
    step: &'static str,
    command: &str,
    host: &HostExec,
    dest_dir: &Path,
) -> crate::runtime::install::agent_installer::InstallerRowDraft {
    let started_at = crate::runtime::install::agent_installer::current_timestamp();
    let Some(path) = resolve_creates(command, host, &[dest_dir]) else {
        return command_error_row(
            step,
            INSTALL_METHOD_NATIVE,
            started_at,
            format!("native update command `{command}` did not resolve"),
        );
    };
    if let Err(error) = host.verify_executable(&path) {
        return command_error_row(step, INSTALL_METHOD_NATIVE, started_at, error.to_string());
    }
    let subcommand = match probe_native_update_subcommand(&path, host, dest_dir) {
        Ok(subcommand) => subcommand,
        Err(failure) => {
            let headline = if failure.command_ran {
                "did not advertise update or upgrade"
            } else {
                "could not be probed for update or upgrade"
            };
            return command_error_row(
                step,
                INSTALL_METHOD_NATIVE,
                started_at,
                format!(
                    "native update command `{command}` {headline} ({})",
                    failure.detail
                ),
            );
        }
    };
    let context = CommandStepContext {
        host,
        dest_dir,
        timeout: UPDATE_COMMAND_TIMEOUT,
    };
    let mut row = run_command_step_with_started_at(
        step,
        INSTALL_METHOD_NATIVE,
        started_at,
        path.clone(),
        &[subcommand.as_str()],
        &context,
    );
    if row.status == "ran" {
        row.version = probe_binary_version(&path, host, &[dest_dir]);
        match InstalledArtifact::of(&path) {
            Ok(artifact) => row.artifact = Some(artifact),
            // The update itself ran; an unreadable result only costs the ownership
            // record, so the next install treats the binary as one it did not put there.
            Err(error) => tracing::warn!(
                %error,
                path = %path.display(),
                "native update could not hash the updated binary; recording no artifact"
            ),
        }
    }
    row
}

// Distinguishes "the command ran and its help lacks the token" from "the probe
// never executed", so the report cannot assert anything about an unseen listing.
struct NativeProbeFailure {
    command_ran: bool,
    detail: String,
}

fn probe_native_update_subcommand(
    path: &Path,
    host: &HostExec,
    dest_dir: &Path,
) -> std::result::Result<String, NativeProbeFailure> {
    let context = CommandStepContext {
        host,
        dest_dir,
        timeout: HELP_PROBE_TIMEOUT,
    };
    let mut command_ran = false;
    let mut failures = Vec::new();
    for args in [&["--help"][..], &["help"][..]] {
        let mut row = run_help_probe(path, args, &context);
        // A spawn error or output-less timeout means the child stalled between
        // fork and exec (a hazard of pre_exec spawns in a heavily threaded
        // process), not that the command lacks the subcommand. Retry once.
        if advertised_subcommand(&row).is_none()
            && (row.status == "error" || row.status == "timeout")
        {
            std::thread::sleep(HELP_PROBE_RETRY_DELAY);
            row = run_help_probe(path, args, &context);
        }
        if let Some(subcommand) = advertised_subcommand(&row) {
            return Ok(subcommand);
        }
        // "ran" and "failed" both mean the command itself executed.
        command_ran |= row.status == "ran" || row.status == "failed";
        failures.push(probe_failure_detail(args[0], &row));
    }
    Err(NativeProbeFailure {
        command_ran,
        detail: failures.join("; "),
    })
}

fn run_help_probe(
    path: &Path,
    args: &[&str],
    context: &CommandStepContext<'_>,
) -> crate::runtime::install::agent_installer::InstallerRowDraft {
    run_command_step_with_started_at(
        STEP_INSTALL,
        INSTALL_METHOD_NATIVE,
        crate::runtime::install::agent_installer::current_timestamp(),
        path.to_path_buf(),
        args,
        context,
    )
}

fn advertised_subcommand(
    row: &crate::runtime::install::agent_installer::InstallerRowDraft,
) -> Option<String> {
    let output = format!("{}\n{}", row.stdout, row.stderr);
    NATIVE_UPDATE_COMMANDS
        .iter()
        .find(|candidate| help_output_contains_command(&output, candidate))
        .map(|candidate| (*candidate).to_owned())
}

// Keep the row's status/exit/output in the detail so "lacks the subcommand" and
// "the probe could not run" stay distinguishable in the report.
fn probe_failure_detail(
    probe_arg: &str,
    row: &crate::runtime::install::agent_installer::InstallerRowDraft,
) -> String {
    let exit = match row.exit_status {
        Some(code) => code.to_string(),
        None => "none".to_owned(),
    };
    let combined = format!("{} {}", row.stdout, row.stderr);
    let flattened = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    let output = if flattened.is_empty() {
        "no output".to_owned()
    } else {
        output_tail(&flattened, PROBE_FAILURE_OUTPUT_TAIL_BYTES).to_owned()
    };
    format!(
        "`{probe_arg}`: status {}, exit {exit}, output: {output}",
        row.status
    )
}

fn output_tail(text: &str, cap: usize) -> &str {
    if text.len() <= cap {
        return text;
    }
    let mut start = text.len() - cap;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn help_output_contains_command(output: &str, command: &str) -> bool {
    output
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
        .any(|token| token == command)
}

struct CommandStepContext<'a> {
    host: &'a HostExec,
    dest_dir: &'a Path,
    timeout: Duration,
}

/// Run an already vetted `program` through the host-exec environment. HOME is the boot-time
/// runtime home threaded down from the entry point, not the daemon's process env, so updater
/// subprocesses stay out of the developer's real home when tests drive the updater in-process.
fn run_command_step_with_started_at(
    step: &'static str,
    method: &'static str,
    started_at: String,
    program: PathBuf,
    args: &[&str],
    context: &CommandStepContext<'_>,
) -> crate::runtime::install::agent_installer::InstallerRowDraft {
    let mut command = context.host.command(&program, &[context.dest_dir]);
    command.args(args);
    // `run_captured` detaches the child, so a native updater probing the
    // terminal cannot prompt-and-block the daemon's uncancellable update task.
    let outcome = match run_captured(&mut command, context.timeout, INSTALLER_OUTPUT_CAP_BYTES) {
        Ok(outcome) => outcome,
        Err(err) => {
            return command_error_row(step, method, started_at, err.to_string());
        }
    };
    match outcome {
        CaptureOutcome::Exited {
            status,
            stdout,
            stderr,
            ..
        } => crate::runtime::install::agent_installer::InstallerRowDraft {
            started_at,
            finished_at: Some(crate::runtime::install::agent_installer::current_timestamp()),
            status: if status.success() { "ran" } else { "failed" }.to_owned(),
            stdout,
            stderr,
            exit_status: status.code(),
            step: step.to_owned(),
            method: Some(method.to_owned()),
            version: None,
            log_dir: None,
            persisted_run_id: None,
            artifact: None,
        },
        CaptureOutcome::TimedOut {
            mut child,
            stdout_reader,
            stderr_reader,
        } => {
            kill_process_group(&mut child);
            let stdout = stdout_reader
                .and_then(join_reader_bounded)
                .unwrap_or_default();
            let (stderr, _) = stderr_reader
                .and_then(join_reader_bounded)
                .unwrap_or_default();
            crate::runtime::install::agent_installer::InstallerRowDraft {
                started_at,
                finished_at: Some(crate::runtime::install::agent_installer::current_timestamp()),
                status: "timeout".to_owned(),
                stdout,
                stderr,
                exit_status: None,
                step: step.to_owned(),
                method: Some(method.to_owned()),
                version: None,
                log_dir: None,
                persisted_run_id: None,
                artifact: None,
            }
        }
        CaptureOutcome::WaitFailed {
            source, mut child, ..
        } => {
            kill_process_group(&mut child);
            command_error_row(step, method, started_at, source.to_string())
        }
    }
}

fn command_error_row(
    step: &'static str,
    method: &'static str,
    started_at: String,
    stderr: String,
) -> crate::runtime::install::agent_installer::InstallerRowDraft {
    crate::runtime::install::agent_installer::InstallerRowDraft {
        started_at,
        finished_at: Some(crate::runtime::install::agent_installer::current_timestamp()),
        status: "error".to_owned(),
        stdout: String::new(),
        stderr,
        exit_status: None,
        step: step.to_owned(),
        method: Some(method.to_owned()),
        version: None,
        log_dir: None,
        persisted_run_id: None,
        artifact: None,
    }
}

#[cfg(test)]
pub(crate) mod tests;
