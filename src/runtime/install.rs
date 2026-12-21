pub mod agent_auto_update;
pub mod agent_installer;
pub mod agent_registry;
pub mod agent_updater;
pub mod agent_version_check;
pub mod github_release;
pub mod install_ownership;
pub mod npm_registry;
pub mod skill_installer;
#[cfg(feature = "stack-self-update")]
pub mod stack_updater;

use std::path::{Path, PathBuf};
use std::time::Instant;

/// Where a provisioning step places a caller's agent archive before install, relative to HOME: one
/// file per archive, named by its lowercase hex sha256.
pub const PLACED_AGENT_ARCHIVES_DIR: &str = ".cache/acp-stack/agent-archives";

/// Canonical operator registry override path; when it exists it shadows the embedded catalog.
pub fn operator_registry_override(home: &Path) -> PathBuf {
    home.join(".config").join("acp-stack").join("agents.toml")
}

/// Canonical destination directory for managed agent binaries (`~/.local/bin`).
pub fn local_bin_dir(home: &Path) -> PathBuf {
    home.join(".local").join("bin")
}

/// Root of the unpacked directory-bundle releases that `~/.local/bin` links into. It must stay
/// outside `sandbox::sensitive_mask_paths`, or sandboxed agents would see an empty directory.
pub fn managed_bundles_dir(home: &Path) -> PathBuf {
    home.join(".local")
        .join("lib")
        .join("acp-stack")
        .join("bundles")
}

pub fn placed_agent_archives_dir(home: &Path) -> PathBuf {
    home.join(PLACED_AGENT_ARCHIVES_DIR)
}

/// One latency line per agent install phase, so a slow install shows where its time went.
pub(crate) fn log_install_phase(subject: &str, phase: &'static str, started: Instant) {
    if crate::tracing_init::latency_lines_enabled() {
        tracing::info!(
            target: crate::tracing_init::LATENCY_TARGET,
            subject,
            phase,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "agent install phase finished"
        );
    }
}
