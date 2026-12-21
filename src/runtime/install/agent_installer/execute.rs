//! Drives one resolved registry entry to completion: harness/adapter sequencing and each field's `shell → npm → github_release` fallback chain.

use super::*;

/// Run the resolved-registry installer WITHOUT holding the state store across steps, returning the rows to persist in order plus the final outcome.
#[allow(clippy::too_many_arguments)]
pub fn install_resolved_capture(
    agent: &AgentConfig,
    entry: &RegistryEntry,
    harness_install: &HarnessInstall,
    agent_env: HashMap<String, String>,
    host: &HostExec,
    dest_dir: &Path,
    progress: Option<&InstallProgress<'_>>,
) -> InstallerSequenceResult {
    install_resolved_capture_with_archives(
        agent,
        entry,
        harness_install,
        None,
        agent_env,
        host,
        dest_dir,
        progress,
    )
}

/// [`install_resolved_capture`] where each component `archives` names installs from that archive.
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_resolved_capture_with_archives(
    agent: &AgentConfig,
    entry: &RegistryEntry,
    harness_install: &HarnessInstall,
    archives: Option<&AgentUpdateComponents>,
    _agent_env: HashMap<String, String>,
    host: &HostExec,
    dest_dir: &Path,
    progress: Option<&InstallProgress<'_>>,
) -> InstallerSequenceResult {
    // Before the prerequisite checks below, which look for `npm` and recipe tools like `node`.
    let started = std::time::Instant::now();
    crate::runtime::node_runtime::ensure_before_install(host.home());
    crate::runtime::install::log_install_phase(&agent.id, "installer_node_runtime_ensure", started);
    let mut rows = Vec::new();
    let installer_env = HashMap::new();
    // An operator adapter override turns the entry adapter-kind, so the sequencing below drives the operator's adapter alongside the managed harness recipe.
    let entry =
        match crate::runtime::install::agent_registry::effective_registry_entry(entry, agent) {
            Ok(entry) => entry,
            Err(err) => {
                return InstallerSequenceResult {
                    outcome: Err(err),
                    rows,
                };
            }
        };
    let entry = &*entry;
    let given = |step: &str| archives.and_then(|archives| archives.given_archive(step));
    // A declared sha256 pin downgrades step-level spawn gates to the header check, which never
    // executes the file; `final_verification` then owns the pin check followed by the probe.
    let pin_declared = agent.expected_sha256.is_some();
    if let Err(err) = entry.ensure_supported() {
        return InstallerSequenceResult {
            outcome: Err(err),
            rows,
        };
    }

    let harness = match entry.harness.as_ref() {
        Some(h) => h,
        None => {
            return InstallerSequenceResult {
                outcome: Err(StackError::RegistryLoad {
                    reason: format!("registry entry `{}` has no harness block", entry.id),
                }),
                rows,
            };
        }
    };
    let harness_step_label = if entry.kind == RegistryKind::Adapter {
        STEP_HARNESS
    } else {
        STEP_INSTALL
    };
    if entry.kind == RegistryKind::Adapter {
        let adapter = match entry.adapter.as_ref() {
            Some(adapter) => adapter,
            None => {
                return InstallerSequenceResult {
                    outcome: Err(StackError::RegistryLoad {
                        reason: format!("registry entry `{}` has no adapter block", entry.id),
                    }),
                    rows,
                };
            }
        };

        // A harness its adapter bundles has no binary of its own to install or keep.
        let kept_harness = match harness_install {
            HarnessInstall::Keep(path) if !harness.install.is_provided_by_adapter() => Some(path),
            HarnessInstall::Keep(_) | HarnessInstall::Install => None,
        };
        if harness.install.is_provided_by_adapter() || kept_harness.is_some() {
            if let Some(path) = kept_harness {
                // The entry's integrity pin names the adapter here, so it is checked on the
                // adapter by `final_verification` and not on the harness.
                let kept = keep_existing_harness(STEP_HARNESS, path, None, host, dest_dir);
                rows.push(kept.row);
                if let Err(err) = kept.outcome {
                    return InstallerSequenceResult {
                        outcome: Err(err),
                        rows,
                    };
                }
            }
            let adapter_chain = install_field(
                &entry.id,
                "adapter.install",
                STEP_ADAPTER,
                &adapter.install,
                adapter.github.as_deref(),
                None,
                &installer_env,
                host,
                dest_dir,
                pin_declared,
                progress,
                adapter.archive_layout(),
                given(STEP_ADAPTER),
            );
            rows.extend(adapter_chain.rows);
            if let Some(err) = adapter_chain.terminal_error {
                return InstallerSequenceResult {
                    outcome: Err(err),
                    rows,
                };
            }

            return final_verification(agent, entry, host, dest_dir, rows);
        }

        // Harness and adapter install in parallel, each walking its own priority chain.
        let harness_dest = dest_dir.to_path_buf();
        let harness_env = installer_env.clone();
        let harness_install = harness.install.clone();
        let harness_github = entry.github.clone();
        let harness_version = agent.harness_version.clone();
        let harness_id = entry.id.clone();
        let adapter_dest = dest_dir.to_path_buf();
        let adapter_env = installer_env.clone();
        let adapter_install = adapter.install.clone();
        let adapter_github = adapter.github.clone();
        let adapter_id = entry.id.clone();
        // Scoped threads so the borrowed `progress` sink can cross, and both handles are joined
        // manually inside the scope so a panicking installer thread lands in `unwrap_or_else`
        // rather than propagating at scope exit.
        let (harness_chain, adapter_chain) = std::thread::scope(|scope| {
            let harness_thread = scope.spawn(move || {
                install_field(
                    &harness_id,
                    "harness.install",
                    STEP_HARNESS,
                    &harness_install,
                    harness_github.as_deref(),
                    harness_version.as_deref(),
                    &harness_env,
                    host,
                    &harness_dest,
                    pin_declared,
                    progress,
                    harness.install.github.as_ref(),
                    given(STEP_HARNESS),
                )
            });
            let adapter_thread = scope.spawn(move || {
                install_field(
                    &adapter_id,
                    "adapter.install",
                    STEP_ADAPTER,
                    &adapter_install,
                    adapter_github.as_deref(),
                    None,
                    &adapter_env,
                    host,
                    &adapter_dest,
                    pin_declared,
                    progress,
                    adapter.archive_layout(),
                    given(STEP_ADAPTER),
                )
            });
            let harness_chain = harness_thread
                .join()
                .unwrap_or_else(|payload| panicked_chain(&entry.id, STEP_HARNESS, payload));
            let adapter_chain = adapter_thread
                .join()
                .unwrap_or_else(|payload| panicked_chain(&entry.id, STEP_ADAPTER, payload));
            (harness_chain, adapter_chain)
        });
        rows.extend(harness_chain.rows);
        rows.extend(adapter_chain.rows);
        if let Some(err) = harness_chain.terminal_error {
            return InstallerSequenceResult {
                outcome: Err(err),
                rows,
            };
        }
        if let Some(err) = adapter_chain.terminal_error {
            return InstallerSequenceResult {
                outcome: Err(err),
                rows,
            };
        }

        return final_verification(agent, entry, host, dest_dir, rows);
    }

    if let HarnessInstall::Keep(path) = harness_install {
        // A native agent's CLI is its ACP entry point, so the entry's integrity pin applies to it.
        let kept = keep_existing_harness(
            harness_step_label,
            path,
            agent.expected_sha256.as_deref(),
            host,
            dest_dir,
        );
        rows.push(kept.row);
        // A kept binary must be as reachable by the workload as a freshly installed one.
        let outcome = kept.outcome.and_then(|artifact| {
            verify_workload_reachable(host, &[agent.command.as_str()])?;
            Ok(InstallerOutcome::AlreadyPresent {
                path: artifact.path,
                sha256: artifact.sha256,
            })
        });
        return InstallerSequenceResult { outcome, rows };
    }

    let chain = install_field(
        &entry.id,
        "harness.install",
        harness_step_label,
        &harness.install,
        entry.github.as_deref(),
        agent.harness_version.as_deref(),
        &installer_env,
        host,
        dest_dir,
        pin_declared,
        progress,
        harness.install.github.as_ref(),
        given(STEP_HARNESS),
    );
    rows.extend(chain.rows);
    if let Some(err) = chain.terminal_error {
        return InstallerSequenceResult {
            outcome: Err(err),
            rows,
        };
    }

    final_verification(agent, entry, host, dest_dir, rows)
}

/// The chain a panicked installer thread leaves. The payload is logged and kept out of the error,
/// whose reason reaches the API.
fn panicked_chain(
    agent_id: &str,
    step_label: &'static str,
    payload: Box<dyn std::any::Any + Send>,
) -> FallbackChain {
    tracing::error!(
        agent_id,
        step = step_label,
        panic = %crate::runtime::init_runner::panic_payload_message(payload.as_ref()),
        "installer thread panicked; the step is recorded as failed",
    );
    FallbackChain {
        rows: vec![InstallerRowDraft::config_error(step_label)],
        terminal_error: Some(StackError::AgentInitializeFailed {
            reason: format!("{step_label} installer thread panicked"),
        }),
    }
}

struct KeptHarness {
    row: InstallerRowDraft,
    outcome: Result<InstalledArtifact>,
}

/// Gate a binary the operator chose to keep exactly as a fresh install is gated, the integrity
/// pin before the spawn probe because the probe executes it, and record it `kept`.
fn keep_existing_harness(
    step_label: &'static str,
    path: &Path,
    expected_sha256: Option<&str>,
    host: &HostExec,
    dest_dir: &Path,
) -> KeptHarness {
    let started_at = current_timestamp();
    let outcome = (|| -> Result<InstalledArtifact> {
        let artifact = InstalledArtifact::of(path)?;
        verify_expected_sha256(expected_sha256, &artifact.sha256)?;
        verify_binary_spawns(path, host, &[dest_dir])?;
        Ok(artifact)
    })();
    let mut row = InstallerRowDraft {
        started_at,
        finished_at: Some(current_timestamp()),
        status: INSTALLER_STATUS_KEPT.to_owned(),
        stdout: format!("kept the existing binary at {}", path.display()),
        stderr: String::new(),
        exit_status: None,
        step: step_label.to_owned(),
        method: None,
        version: None,
        log_dir: None,
        persisted_run_id: None,
        artifact: None,
    };
    match &outcome {
        Ok(artifact) => {
            row.version = probe_binary_version(path, host, &[dest_dir]);
            row.artifact = Some(artifact.clone());
        }
        Err(err) => {
            row.status = "failed".to_owned();
            row.stderr = crate::error::persisted_report(err);
        }
    }
    KeptHarness { row, outcome }
}

/// Result of walking the `[shell, npm, github]` chain for one install field; `terminal_error` is `None` when any path succeeded.
pub(crate) struct FallbackChain {
    pub(crate) rows: Vec<InstallerRowDraft>,
    pub(crate) terminal_error: Option<StackError>,
}

/// Fold the per-path outcomes into one error: a lone attempt keeps its typed error, several collapse into `AgentInstallAllPathsFailed`.
fn terminal_error_from(
    attempts: &[(&'static str, String)],
    last_error: Option<StackError>,
) -> Option<StackError> {
    if attempts.len() <= 1
        && let Some(error) = last_error
    {
        return Some(error);
    }
    if attempts.is_empty() {
        return None;
    }
    // Recorded attempts with no typed error still must not read as success.
    let summary = attempts
        .iter()
        .map(|(path, error)| format!("{path}: {error}"))
        .collect::<Vec<_>>()
        .join("; ");
    Some(StackError::AgentInstallAllPathsFailed { summary })
}

/// Try each install path declared on the field in priority order (shell → npm → github_release for floating versions; github → npm for pinned), recording every attempt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_one_with_fallback(
    agent_id: &str,
    field: &str,
    step_label: &'static str,
    install: &InstallSet,
    github_url: Option<&str>,
    version_pin: Option<&str>,
    env: &HashMap<String, String>,
    host: &HostExec,
    dest_dir: &Path,
    pin_declared: bool,
    progress: Option<&InstallProgress<'_>>,
) -> FallbackChain {
    let mut remaining = install.clone();
    let mut rows = Vec::new();
    let mut last_error: Option<StackError> = None;
    let mut missing_tools = BTreeSet::new();
    let mut attempts: Vec<(&'static str, String)> = Vec::new();
    loop {
        let spec = match step_runners::select_install_path(
            agent_id,
            field,
            &remaining,
            github_url,
            version_pin,
        ) {
            Ok(spec) => spec,
            Err(err) => {
                if rows.is_empty() {
                    rows.push(InstallerRowDraft::config_error(step_label));
                    return FallbackChain {
                        rows,
                        terminal_error: Some(err),
                    };
                }
                // The `else` arm is defensive so a select error can never be silently dropped.
                let terminal_error = if last_error.is_some() {
                    terminal_error_from(&attempts, last_error)
                } else {
                    Some(err)
                };
                return FallbackChain {
                    rows,
                    terminal_error,
                };
            }
        };
        let kind = path_kind_of(&spec);
        let missing_for_path = missing_required_tools(&spec, host, dest_dir);
        if !missing_for_path.is_empty() {
            attempts.push((
                path_label_of(kind),
                format!("skipped, missing tools: {}", missing_for_path.join(", ")),
            ));
            for tool in missing_for_path {
                missing_tools.insert(tool);
            }
            match kind {
                InstallPathKind::Shell => remaining.shell = None,
                InstallPathKind::Npm => remaining.npm = None,
                InstallPathKind::Github => remaining.github = None,
            }
            if remaining.shell.is_none() && remaining.npm.is_none() && remaining.github.is_none() {
                return exhausted_after_missing_prerequisites(
                    agent_id,
                    field,
                    step_label,
                    rows,
                    &attempts,
                    last_error,
                    missing_tools,
                );
            }
            continue;
        }
        let step = run_guarded_install_step(step_label, path_label_of(kind), progress, || {
            run_install_step(step_label, spec, env, host, dest_dir, pin_declared)
        });
        rows.push(step.row);
        match step.outcome {
            Ok(_) => {
                return FallbackChain {
                    rows,
                    terminal_error: None,
                };
            }
            Err(err) => {
                attempts.push((path_label_of(kind), err.public_message()));
                last_error = Some(err);
                // Drop the exhausted path so the next select resolves a different one.
                match kind {
                    InstallPathKind::Shell => remaining.shell = None,
                    InstallPathKind::Npm => remaining.npm = None,
                    InstallPathKind::Github => remaining.github = None,
                }
            }
        }
        if remaining.shell.is_none() && remaining.npm.is_none() && remaining.github.is_none() {
            return FallbackChain {
                rows,
                terminal_error: terminal_error_from(&attempts, last_error),
            };
        }
    }
}

/// [`install_one_with_fallback`], or [`install_given_archive`] when the caller gave this field an
/// archive and `layout` places it.
#[allow(clippy::too_many_arguments)]
fn install_field(
    agent_id: &str,
    field: &str,
    step_label: &'static str,
    install: &InstallSet,
    github_url: Option<&str>,
    version_pin: Option<&str>,
    env: &HashMap<String, String>,
    host: &HostExec,
    dest_dir: &Path,
    pin_declared: bool,
    progress: Option<&InstallProgress<'_>>,
    layout: Option<&GithubInstall>,
    given: Option<(&GivenArchive, &str)>,
) -> FallbackChain {
    let Some((archive, version)) = given else {
        return install_one_with_fallback(
            agent_id,
            field,
            step_label,
            install,
            github_url,
            version_pin,
            env,
            host,
            dest_dir,
            pin_declared,
            progress,
        );
    };
    let Some(layout) = layout else {
        return FallbackChain {
            rows: vec![InstallerRowDraft::config_error(step_label)],
            terminal_error: Some(StackError::AgentArchiveUnsupported {
                agent_id: agent_id.to_owned(),
                step: step_label,
            }),
        };
    };
    install_given_archive(
        agent_id,
        field,
        step_label,
        layout,
        github_url,
        archive,
        version,
        host,
        dest_dir,
        pin_declared,
        progress,
    )
}

/// Install one field from a caller-supplied archive laid out as `layout`, recording `version`.
/// It has no fallback: a refused archive never drops into the catalog's own recipes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_given_archive(
    agent_id: &str,
    field: &str,
    step_label: &'static str,
    layout: &GithubInstall,
    github_url: Option<&str>,
    archive: &GivenArchive,
    version: &str,
    host: &HostExec,
    dest_dir: &Path,
    pin_declared: bool,
    progress: Option<&InstallProgress<'_>>,
) -> FallbackChain {
    let spec = match step_runners::resolve_github_install(
        agent_id,
        field,
        github_url,
        layout,
        Some(version),
        Some(archive),
    ) {
        Ok(spec) => spec,
        Err(err) => {
            return FallbackChain {
                rows: vec![InstallerRowDraft::config_error(step_label)],
                terminal_error: Some(err),
            };
        }
    };
    let step = run_guarded_install_step(step_label, INSTALL_METHOD_GITHUB, progress, || {
        run_install_step(
            step_label,
            spec,
            &HashMap::new(),
            host,
            dest_dir,
            pin_declared,
        )
    });
    FallbackChain {
        rows: vec![step.row],
        terminal_error: step.outcome.err(),
    }
}

/// Run one resolved step behind a panic guard: the guard finalizes the `running` row as `error` before resuming the unwind, or the row reads as in-flight forever.
pub(super) fn run_guarded_install_step(
    step_label: &'static str,
    method: &'static str,
    progress: Option<&InstallProgress<'_>>,
    run: impl FnOnce() -> StepResult,
) -> StepResult {
    let run_id =
        progress.and_then(|progress| begin_tracked_step(progress, step_label, Some(method)));
    let started = std::time::Instant::now();
    let step = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(step) => step,
        Err(payload) => {
            let mut row = InstallerRowDraft {
                started_at: current_timestamp(),
                finished_at: Some(current_timestamp()),
                status: "error".to_owned(),
                stdout: String::new(),
                stderr: format!("installer step `{step_label}` panicked"),
                exit_status: None,
                step: step_label.to_owned(),
                method: Some(method.to_owned()),
                version: None,
                log_dir: None,
                persisted_run_id: None,
                artifact: None,
            };
            if let Some(progress) = progress {
                finalize_tracked_step(progress, run_id, &mut row);
            }
            std::panic::resume_unwind(payload);
        }
    };
    crate::runtime::install::log_install_phase(step_label, method, started);
    let mut step = step;
    if let Some(progress) = progress {
        finalize_tracked_step(progress, run_id, &mut step.row);
    }
    step
}

pub(super) fn exhausted_after_missing_prerequisites(
    agent_id: &str,
    field: &str,
    step_label: &'static str,
    mut rows: Vec<InstallerRowDraft>,
    attempts: &[(&'static str, String)],
    last_error: Option<StackError>,
    missing_tools: BTreeSet<String>,
) -> FallbackChain {
    if !rows.is_empty() {
        return FallbackChain {
            rows,
            terminal_error: terminal_error_from(attempts, last_error),
        };
    }
    rows.push(InstallerRowDraft::config_error(step_label));
    FallbackChain {
        rows,
        terminal_error: Some(StackError::AgentInstallerPrerequisitesMissing {
            agent_id: agent_id.to_owned(),
            step: field.to_owned(),
            tools: missing_tools.into_iter().collect(),
        }),
    }
}

#[derive(Debug, Clone, Copy)]
enum InstallPathKind {
    Shell,
    Npm,
    Github,
}

fn path_label_of(kind: InstallPathKind) -> &'static str {
    match kind {
        InstallPathKind::Shell => INSTALL_METHOD_SHELL,
        InstallPathKind::Npm => INSTALL_METHOD_NPM,
        InstallPathKind::Github => INSTALL_METHOD_GITHUB,
    }
}

fn path_kind_of(spec: &ResolvedInstallSpec) -> InstallPathKind {
    match spec {
        ResolvedInstallSpec::Shell { .. } => InstallPathKind::Shell,
        ResolvedInstallSpec::Npm { .. } => InstallPathKind::Npm,
        ResolvedInstallSpec::GithubRelease { .. } => InstallPathKind::Github,
    }
}

pub(super) fn missing_required_tools(
    spec: &ResolvedInstallSpec,
    host: &HostExec,
    dest_dir: &Path,
) -> Vec<String> {
    let required_tools: Vec<&str> = match spec {
        ResolvedInstallSpec::Shell { required_tools, .. } => {
            required_tools.iter().map(String::as_str).collect()
        }
        ResolvedInstallSpec::Npm { .. } => vec!["npm"],
        ResolvedInstallSpec::GithubRelease { .. } => Vec::new(),
    };
    required_tools
        .into_iter()
        .filter(|tool| resolve_creates(tool, host, &[dest_dir]).is_none())
        .map(str::to_owned)
        .collect()
}
