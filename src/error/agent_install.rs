//! Agent install/registry/release-asset error helpers, covering the
//! install-time half of `agent.*` plus `init.*`, `deps.*`, and `stack.*`.

use http::StatusCode;
use serde_json::{Map, Value};

use super::StackError;

/// Display tail for [`StackError::StackUpdateBinarySwap`]: silent when the
/// rollback restored everything, explicit when the install dir may be broken.
pub(super) fn stack_update_rollback_suffix(rollback_errors: &[String]) -> String {
    if rollback_errors.is_empty() {
        return String::new();
    }
    format!("; rollback errors: {}", rollback_errors.join("; "))
}

/// The rejected declaration, so a client routes on the field rather than the message.
pub(super) fn public_details(err: &StackError) -> Option<Map<String, Value>> {
    let StackError::InitStarterConfigOnly { field } = err else {
        return None;
    };
    Some(Map::from_iter([(
        "field".to_owned(),
        Value::String((*field).to_owned()),
    )]))
}

pub(super) fn error_code(err: &StackError) -> Option<&'static str> {
    use StackError::*;
    Some(match err {
        AgentConfigProvision { .. } => "agent.config_provision_failed",
        AgentNotConfigured => "agent.not_configured",
        AgentInstallerFailed { .. } => "agent.installer_failed",
        AgentInstallerCreatesMissing { .. } => "agent.installer_creates_missing",
        AgentInstallerBinaryUnrunnable { .. } => "agent.installer_binary_unrunnable",
        AgentInstallerPrerequisitesMissing { .. } => "agent.installer_prerequisites_missing",
        AgentInstallerTimeout => "agent.installer_timeout",
        AgentInstallerLogPersist { .. } => "agent.installer_log_persist_failed",
        AgentRegistryMissing { .. } => "agent.registry_missing",
        AgentPlaceholderConfigured => "agent.placeholder_configured",
        InitRunCorrupted { .. } => "init.run_corrupted",
        InitStepPanicked { .. } => "init.step_panicked",
        InitStarterConfigOnly { .. } => "init.starter_config_only",
        DepsApplyFailed { .. } => "deps.apply_failed",
        DepsApplyInFlight { .. } => "deps.apply_in_flight",
        DepsApplyRunNotFound { .. } => "deps.apply_run_not_found",
        AgentUnsupported { .. } => "agent.unsupported",
        AgentCheckStale => "agent.check_stale",
        RegistryLoad { .. } => "agent.registry_load_failed",
        SkillInstallInvalidSource { .. } => "agent.skill_install_invalid_source",
        SkillInstallSourceMissing { .. } => "agent.skill_install_source_missing",
        SkillInstallInvalidName { .. } => "agent.skill_install_invalid_name",
        SkillInstallSkillMissing { .. } => "agent.skill_install_missing_skill",
        SkillInstallTargetConflict { .. } => "agent.skill_install_target_conflict",
        SkillInstallFailed { .. } => "agent.skill_install_failed",
        SkillNotInstalled { .. } => "agent.skill_not_installed",
        SkillSourceNotConfigured { .. } => "agent.skill_source_not_configured",
        AgentInstallAllPathsFailed { .. } => "agent.install_all_paths_failed",
        AgentVersionUnsupported { .. } => "agent.version_unsupported",
        AgentBinaryInspect { .. } => "agent.binary_inspect_failed",
        DomainRateLimited { .. } => "agent.domain_rate_limited",
        GithubReleaseFetch { .. } => "agent.github_release_fetch_failed",
        NpmRegistryFetch { .. } => "agent.npm_registry_fetch_failed",
        NpmRegistryEmptyVersion { .. } => "agent.npm_registry_empty_version",
        GithubReleaseAssetNotFound { .. } => "agent.github_release_asset_not_found",
        GithubReleaseAssetAmbiguous { .. } => "agent.github_release_asset_ambiguous",
        GithubReleaseArchiveExtract { .. } => "agent.github_release_archive_extract_failed",
        GithubReleaseChecksumMismatch { .. } => "agent.github_release_checksum_mismatch",
        AgentArchiveUnsupported { .. } => "agent.archive_unsupported",
        AgentArchiveFetch { .. } => "agent.archive_fetch_failed",
        AgentArchiveRejected { .. } => "agent.archive_rejected",
        StackUpdateBinarySwap { .. } => "stack.update_binary_swap_failed",
        UnsupportedHostArch { .. } => "agent.unsupported_host_arch",
        AgentSha256Mismatch { .. } => "agent.sha256_mismatch",
        _ => return None,
    })
}

pub(super) fn public_message(err: &StackError) -> Option<String> {
    use StackError::*;
    Some(match err {
        AgentConfigProvision { .. } => "failed to provision agent config".to_owned(),
        AgentNotConfigured => {
            "agent is not configured; declare [agent].id matching a registry entry, or provide an [agent.install] shell recipe"
                .to_owned()
        }
        AgentInstallerFailed { exit, .. } => match exit {
            Some(code) => format!("agent installer exited with status {code}"),
            None => "agent installer terminated without an exit status".to_owned(),
        },
        AgentInstallerCreatesMissing { name } => {
            format!("agent installer ran but `creates = {name}` did not resolve afterwards")
        }
        // The I/O source embeds the binary path; the public surface stays static.
        AgentInstallerBinaryUnrunnable { .. } => {
            "agent installer produced a binary that cannot be spawned on this host".to_owned()
        }
        AgentInstallerPrerequisitesMissing {
            agent_id,
            step,
            tools,
        } => {
            format!(
                "agent `{agent_id}` {step} requires missing install tools: {}",
                tools.join(", ")
            )
        }
        AgentInstallerTimeout => "agent installer hit the configured timeout".to_owned(),
        AgentInstallerLogPersist { .. } => "failed to persist the installer log".to_owned(),
        AgentRegistryMissing { id } => format!("ACP registry does not contain agent `{id}`"),
        AgentPlaceholderConfigured => {
            "config has legacy placeholder agent; select a real supported agent before starting the runtime".to_owned()
        }
        // Reasons can embed serde errors echoing recorded init args (which hold
        // local paths), so the public surface stays static.
        InitRunCorrupted { .. } => "init run state is corrupted".to_owned(),
        // The raw panic message can carry local diagnostics, so the public
        // surface names only the step.
        InitStepPanicked { kind, .. } => format!("init step `{kind}` failed unexpectedly"),
        InitStarterConfigOnly { field } => {
            format!("`{field}` applies only when creating a starter config")
        }
        // Deliberately omits `summary`: it can carry operator shell text and
        // exit detail that should not leave the host over the API.
        DepsApplyFailed { apply_run_id, .. } => {
            format!("dependency apply produced failing actions (apply_run_id={apply_run_id})")
        }
        DepsApplyInFlight { apply_run_id } => {
            format!("a dependency apply is already running (apply_run_id={apply_run_id})")
        }
        DepsApplyRunNotFound { apply_run_id } => {
            format!("no dependency apply run matches `{apply_run_id}`")
        }
        AgentUnsupported { name } => {
            format!("{name} is not currently supported. Please try a different agent.")
        }
        AgentCheckStale => {
            "one or more managed agent components are stale or missing; re-run `acps agent install` to upgrade".to_owned()
        }
        // Reasons name override-file paths and I/O sources at the call sites.
        RegistryLoad { .. } => "agent registry could not be loaded".to_owned(),
        SkillInstallInvalidSource { source_id } => format!("invalid skill source `{source_id}`"),
        SkillInstallSourceMissing { source_id } => {
            format!("skill source `{source_id}` is not available")
        }
        SkillInstallInvalidName { name } => format!("invalid skill name `{name}`"),
        SkillInstallSkillMissing { source_id, skill } => {
            format!("skill `{skill}` was not found in source `{source_id}`")
        }
        // The conflict reasons are static phrases; the target path stays out.
        SkillInstallTargetConflict { reason, .. } => {
            format!("skill install target conflict: {reason}")
        }
        // Reasons name skill paths and I/O sources at the call sites.
        SkillInstallFailed { .. } => "skill install failed".to_owned(),
        SkillNotInstalled { skill } => format!("skill `{skill}` is not installed"),
        SkillSourceNotConfigured { alias } => {
            format!("skill source `{alias}` is not configured")
        }
        AgentInstallAllPathsFailed { summary } => {
            format!("all install paths failed: {summary}")
        }
        AgentVersionUnsupported {
            agent_id,
            version,
            reason,
        } => format!("agent `{agent_id}` cannot install version `{version}` of its CLI: {reason}"),
        // The path and I/O source name the operator's filesystem layout.
        AgentBinaryInspect { .. } => "failed to inspect an installed agent binary".to_owned(),
        DomainRateLimited {
            domain,
            retry_after_secs,
        } => {
            format!("requests to {domain} are rate limited; retry in {retry_after_secs}s")
        }
        GithubReleaseFetch { repo, .. } => format!("failed to query GitHub Releases for {repo}"),
        NpmRegistryFetch { package, .. } => {
            format!("failed to query npm registry for `{package}`")
        }
        NpmRegistryEmptyVersion { package } => {
            format!("npm registry returned an empty version for `{package}`")
        }
        GithubReleaseAssetNotFound { repo, pattern } => {
            format!("no release asset for {repo} matched pattern `{pattern}`")
        }
        GithubReleaseAssetAmbiguous {
            repo,
            pattern,
            matches,
        } => format!(
            "{matches} release assets for {repo} matched pattern `{pattern}`; expected exactly one"
        ),
        // Reasons name destination paths and I/O sources at the call sites.
        GithubReleaseArchiveExtract { repo, .. } => {
            format!("failed to extract release archive from {repo}")
        }
        GithubReleaseChecksumMismatch {
            repo,
            asset,
            expected,
            actual,
        } => format!(
            "release asset `{asset}` from {repo} failed sha256 verification: expected {expected}, got {actual}"
        ),
        AgentArchiveUnsupported { .. }
        | AgentArchiveFetch { .. }
        | AgentArchiveRejected { .. } => err.to_string(),
        // Deliberately omits the path and OS error: local install-dir layout
        // should not leave the host over the API.
        StackUpdateBinarySwap { rollback_errors, .. } => if rollback_errors.is_empty() {
            "stack update failed to replace binaries; the previous binaries were restored"
        } else {
            "stack update failed to replace binaries and rollback did not fully restore them"
        }
        .to_owned(),
        UnsupportedHostArch { arch } => {
            format!("unsupported host architecture `{arch}` for GitHub Release install")
        }
        AgentSha256Mismatch { expected, actual } => {
            format!("agent binary sha256 mismatch: expected {expected}, got {actual}")
        }
        _ => return None,
    })
}

pub(super) fn http_status(err: &StackError) -> Option<StatusCode> {
    use StackError::*;
    Some(match err {
        AgentConfigProvision { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        AgentNotConfigured => StatusCode::BAD_REQUEST,
        AgentPlaceholderConfigured => StatusCode::BAD_REQUEST,
        AgentUnsupported { .. } => StatusCode::BAD_REQUEST,
        AgentVersionUnsupported { .. } | AgentArchiveUnsupported { .. } => StatusCode::BAD_REQUEST,
        InitStarterConfigOnly { .. } => StatusCode::BAD_REQUEST,
        AgentCheckStale => StatusCode::CONFLICT,
        SkillInstallInvalidSource { .. }
        | SkillInstallInvalidName { .. }
        | SkillInstallSkillMissing { .. } => StatusCode::BAD_REQUEST,
        SkillInstallTargetConflict { .. } => StatusCode::CONFLICT,
        SkillNotInstalled { .. } | SkillSourceNotConfigured { .. } => StatusCode::NOT_FOUND,
        DepsApplyInFlight { .. } => StatusCode::CONFLICT,
        DepsApplyRunNotFound { .. } => StatusCode::NOT_FOUND,
        DomainRateLimited { .. } => StatusCode::SERVICE_UNAVAILABLE,
        AgentInstallerFailed { .. }
        | AgentInstallerCreatesMissing { .. }
        | AgentInstallerBinaryUnrunnable { .. }
        | AgentInstallerPrerequisitesMissing { .. }
        | AgentInstallerTimeout
        | AgentInstallerLogPersist { .. }
        | AgentRegistryMissing { .. }
        | InitRunCorrupted { .. }
        | InitStepPanicked { .. }
        | DepsApplyFailed { .. }
        | RegistryLoad { .. }
        | SkillInstallSourceMissing { .. }
        | SkillInstallFailed { .. }
        | AgentInstallAllPathsFailed { .. }
        | AgentBinaryInspect { .. }
        | GithubReleaseFetch { .. }
        | NpmRegistryFetch { .. }
        | NpmRegistryEmptyVersion { .. }
        | GithubReleaseAssetNotFound { .. }
        | GithubReleaseAssetAmbiguous { .. }
        | GithubReleaseArchiveExtract { .. }
        | GithubReleaseChecksumMismatch { .. }
        | AgentArchiveFetch { .. }
        | AgentArchiveRejected { .. }
        | StackUpdateBinarySwap { .. }
        | UnsupportedHostArch { .. }
        | AgentSha256Mismatch { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        _ => return None,
    })
}
