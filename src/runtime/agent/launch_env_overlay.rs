//! The launch-env overlay: variables a client sets for every agent adapter spawn. It is
//! persisted in the runtime home, layered into each spawn's env, and pushed to a running
//! adapter through `_acpStack/launch_env` beside the provider env.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{
    Config, MAX_WORKLOAD_ENV_COUNT, MAX_WORKLOAD_ENV_NAME_BYTES, MAX_WORKLOAD_ENV_VALUE_BYTES,
    agent_env_declares, is_valid_secret_ref_name, runtime_written_conflict,
};
use crate::error::{Result, StackError};
use crate::fs_util::{atomic_write_owner_only, create_dir_owner_only};
use crate::runtime::agent::provider_keys::agent_provider_env_names;

const LAUNCH_ENV_OVERLAY_FILE: &str = "launch-env-overlay.json";
const LAUNCH_ENV_OVERLAY_FIELD: &str = "env";

#[derive(Serialize, Deserialize)]
struct LaunchEnvOverlayFile {
    env: BTreeMap<String, String>,
}

fn overlay_path(home: &Path) -> PathBuf {
    home.join(".config")
        .join("acp-stack")
        .join(LAUNCH_ENV_OVERLAY_FILE)
}

/// The persisted overlay; empty until one is set.
pub fn read_launch_env_overlay(home: &Path) -> Result<BTreeMap<String, String>> {
    let path = overlay_path(home);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => return Err(StackError::ConfigRead { path, source }),
    };
    let file: LaunchEnvOverlayFile =
        serde_json::from_str(&text).map_err(|error| StackError::StateInvalidJson {
            field: "launch-env-overlay.json",
            reason: format!("{error}; PUT /v1/agent/launch-env replaces it"),
        })?;
    Ok(file.env)
}

/// Replace the persisted overlay with `env`.
pub fn write_launch_env_overlay(home: &Path, env: &BTreeMap<String, String>) -> Result<()> {
    let path = overlay_path(home);
    let body = serde_json::to_string_pretty(&LaunchEnvOverlayFile { env: env.clone() }).map_err(
        |error| StackError::StateInvalidJson {
            field: "launch-env-overlay.json",
            reason: error.to_string(),
        },
    )?;
    if let Some(parent) = path.parent() {
        create_dir_owner_only(parent)?;
    }
    atomic_write_owner_only(&path, body.as_bytes())
}

/// Refuse an overlay a spawn could not take whole: a malformed name or value, or a name any
/// other spawn source sets, which would decide its value instead.
pub fn validate_launch_env_overlay(config: &Config, env: &BTreeMap<String, String>) -> Result<()> {
    if env.len() > MAX_WORKLOAD_ENV_COUNT {
        return Err(invalid_overlay(format!(
            "sets {} variables, exceeding the limit of {MAX_WORKLOAD_ENV_COUNT}",
            env.len()
        )));
    }
    let provider_names: BTreeSet<&str> = std::iter::once(&config.agent)
        .chain(config.array.targets.iter().map(|target| &target.agent))
        .flat_map(|agent| agent_provider_env_names(&agent.id))
        .collect();
    for (name, value) in env {
        if name.len() > MAX_WORKLOAD_ENV_NAME_BYTES || !is_valid_secret_ref_name(name) {
            return Err(invalid_overlay(format!(
                "variable names must match [A-Za-z_][A-Za-z0-9_]* and be at most {MAX_WORKLOAD_ENV_NAME_BYTES} bytes"
            )));
        }
        if value.len() > MAX_WORKLOAD_ENV_VALUE_BYTES || value.contains('\0') {
            return Err(invalid_overlay(format!(
                "value for `{name}` must be at most {MAX_WORKLOAD_ENV_VALUE_BYTES} bytes with no NUL byte"
            )));
        }
        let conflict = runtime_written_conflict(config, name)
            .or_else(|| {
                provider_names
                    .contains(name.as_str())
                    .then(|| "provider credentials set it".to_owned())
            })
            .or_else(|| {
                config
                    .workspace
                    .sandbox
                    .workload_env
                    .contains_key(name)
                    .then(|| "[workspace.sandbox].workload_env sets it".to_owned())
            })
            .or_else(|| {
                std::iter::once(&config.agent)
                    .chain(config.array.targets.iter().map(|target| &target.agent))
                    .any(|agent| agent_env_declares(&agent.env, name))
                    .then(|| "[agent].env supplies it".to_owned())
            });
        if let Some(reason) = conflict {
            return Err(invalid_overlay(format!("must not set `{name}`; {reason}")));
        }
    }
    Ok(())
}

fn invalid_overlay(reason: String) -> StackError {
    StackError::InvalidParam {
        field: LAUNCH_ENV_OVERLAY_FIELD,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn an_overlay_round_trips_through_the_home_and_starts_empty() {
        let home = tempfile::tempdir().expect("home");
        assert!(
            read_launch_env_overlay(home.path())
                .expect("empty")
                .is_empty()
        );
        let env = overlay(&[
            ("PI_ACP_SUBAGENT_LIMIT", "5"),
            ("PI_ACP_TERMINAL_REPLAY", "full"),
        ]);

        write_launch_env_overlay(home.path(), &env).expect("write");

        assert_eq!(read_launch_env_overlay(home.path()).expect("read"), env);
    }

    #[test]
    fn an_overlay_refuses_names_another_spawn_source_sets() {
        let toml_text = include_str!("../../../tests/fixtures/valid-opencode-stack.toml");
        let mut config = crate::config::load_config_from_str(toml_text).expect("config parses");
        config.agent.id = "pi".to_owned();
        config.agent.env = vec!["OPENROUTER_API_KEY".to_owned()];
        assert!(
            validate_launch_env_overlay(&config, &overlay(&[("PI_ACP_SUBAGENTS", "1")])).is_ok()
        );
        for name in [
            "PI_ACP_PI_BIN",
            "PATH",
            "OPENROUTER_API_KEY",
            "ACPS_SANDBOX",
            "bad-name",
        ] {
            let error = validate_launch_env_overlay(&config, &overlay(&[(name, "1")]))
                .expect_err("refused");
            assert!(
                matches!(error, StackError::InvalidParam { field: "env", .. }),
                "{name}: {error}"
            );
        }
    }
}
