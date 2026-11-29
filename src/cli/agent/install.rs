use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::{Result, StackError};
use crate::fs_util::{
    create_dir_owner_only, home_dir, parent_dir, pre_create_owner_only, set_owner_only_file,
};
use crate::runtime::agent::provider_keys::{
    resolve_agent_environment, resolve_agent_environment_without_secrets,
};
use crate::runtime::install::agent_installer::{HarnessInstall, install_resolved, run_installer};
use crate::runtime::install::agent_registry::RegistryCatalog;
use crate::runtime::process_runner::HostExec;
use crate::runtime::workspace_sources::workspace_init::prepare_workspace_base_dirs;
use crate::secrets::SecretStore;
use crate::state::{StateStore, default_state_path};

use super::{AgentDaemonArgs, AgentInstallArgs, AgentRestartArgs};
use crate::cli::core::{
    OutputFormat, daemon_base_url, print_json, resolve_admin_key, validate_local_admin_key,
};

pub(super) fn run_agent_daemon_post(
    args: AgentDaemonArgs,
    path: &'static str,
    label: &'static str,
    output: OutputFormat,
) -> Result<()> {
    let config = Config::load_from_default_path()?;
    let admin_key = resolve_admin_key(args.admin_key, std::io::stdin().is_terminal())?;
    let base_url = daemon_base_url(config.api.public_url.as_deref(), &config.api.bind)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| StackError::ServeIo { source })?;
    let body = runtime.block_on(post_agent_daemon(&base_url, path, &admin_key))?;
    print_agent_daemon_result(&body, label, output)
}

pub(in crate::cli) fn run_agent_restart(
    args: AgentRestartArgs,
    output: OutputFormat,
) -> Result<()> {
    let config = Config::load_from_default_path()?;
    let admin_key = resolve_admin_key(args.admin_key, std::io::stdin().is_terminal())?;
    let base_url = daemon_base_url(config.api.public_url.as_deref(), &config.api.bind)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| StackError::ServeIo { source })?;
    let path = if args.command.is_some() {
        "/v1/agent/restart?auto=true"
    } else {
        "/v1/agent/restart"
    };
    let body = runtime.block_on(post_agent_daemon(&base_url, path, &admin_key))?;
    print_agent_daemon_result(&body, "restart", output)
}

fn print_agent_daemon_result(
    body: &serde_json::Value,
    label: &'static str,
    output: OutputFormat,
) -> Result<()> {
    if output.is_json() {
        print_json(body.get("data").unwrap_or(body))?;
        return Ok(());
    }
    if label == "restart" && body["data"]["outcome"] == "queued" {
        let target_id = body["data"]["target_id"].as_str().unwrap_or("unknown");
        let already_queued = body["data"]["already_queued"].as_bool() == Some(true);
        println!("agent restart: queued");
        println!("target: {target_id}");
        if already_queued {
            println!("status: already_queued");
        }
        return Ok(());
    }
    if label == "start" || label == "restart" {
        let pid = body["data"]["pid"]
            .as_u64()
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        println!("agent {label}: running");
        println!("pid: {pid}");
    } else {
        let exit_status = body["data"]["exit_status"]
            .as_i64()
            .map(|status| status.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        println!("agent stop: stopped");
        println!("exit_status: {exit_status}");
    }
    Ok(())
}

pub(super) async fn post_agent_daemon(
    base_url: &str,
    path: &'static str,
    admin_key: &str,
) -> Result<serde_json::Value> {
    let url = format!("{}{}", base_url.trim_end_matches('/'), path);
    let response = crate::http_client::client_builder()
        .build()
        .map_err(|source| StackError::AgentApiRequest { path, source })?
        .post(url)
        .bearer_auth(admin_key)
        .send()
        .await
        .map_err(|source| StackError::AgentApiRequest { path, source })?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|source| StackError::AgentApiRequest { path, source })?;
    if !status.is_success() {
        return Err(StackError::AgentApiStatus { path, status, body });
    }
    serde_json::from_str(&body).map_err(|err| StackError::AgentInitializeFailed {
        reason: format!("agent API response was not JSON: {err}"),
    })
}

pub(super) fn run_agent_install(args: AgentInstallArgs, output: OutputFormat) -> Result<()> {
    let admin_key = resolve_admin_key(args.admin_key, std::io::stdin().is_terminal())?;
    validate_local_admin_key(&admin_key)?;
    if !output.is_json() {
        println!("progress: preparing agent install");
    }
    let home = home_dir()?;
    let config = Config::load_from_default_path()?;

    let state_path = default_state_path(&home);
    let state_dir = parent_dir(&state_path)?;
    create_dir_owner_only(state_dir)?;
    pre_create_owner_only(&state_path)?;
    let store = StateStore::open(&state_path)?;
    store.migrate()?;
    set_owner_only_file(&state_path)?;

    let host = HostExec::new(&home, &config.workspace.sandbox)?;
    prepare_workspace_base_dirs(&config.workspace)?;
    let log_base = crate::state::default_installer_log_base(&home);

    let outcome = if let Some(install) = config.agent.install.as_ref() {
        if !output.is_json() {
            println!("progress: running configured agent installer");
        }
        // Operator escape-hatch shell recipe takes precedence over the embedded registry.
        let env = resolve_agent_env_for_cli(&home, &config)?;
        let expected_sha256 = config.agent.expected_sha256.clone();
        run_installer(
            &config.agent.id,
            &config.agent.command,
            install,
            expected_sha256.as_deref(),
            env,
            &host,
            &store,
            Some(&log_base),
        )?
    } else {
        if !output.is_json() {
            println!("progress: resolving agent install plan");
        }
        let registry = RegistryCatalog::load_with_override(&operator_registry_override(&home))?;
        let entry = registry.lookup_required(&config.agent.id)?;
        let dest = local_bin_dir(&home);
        if !output.is_json() {
            println!("progress: installing resolved agent artifacts");
        }
        install_resolved(
            &config.agent,
            entry,
            &HarnessInstall::Install,
            None,
            Default::default(),
            &host,
            &dest,
            &store,
            Some(&log_base),
        )?
    };

    if output.is_json() {
        print_json(&serde_json::json!({
            "status": outcome.label(),
            "path": outcome.path().display().to_string(),
            "sha256": outcome.sha256(),
        }))?;
    } else {
        println!("agent install: {}", outcome.label());
        println!("path: {}", outcome.path().display());
        println!("sha256: {}", outcome.sha256());
    }
    Ok(())
}

pub(in crate::cli) fn operator_registry_override(home: &Path) -> PathBuf {
    crate::runtime::install::operator_registry_override(home)
}

pub(super) fn local_bin_dir(home: &Path) -> PathBuf {
    crate::runtime::install::local_bin_dir(home)
}

pub(super) fn resolve_agent_env_for_cli(
    home: &Path,
    config: &Config,
) -> Result<HashMap<String, String>> {
    if let Some(environment) = resolve_agent_environment_without_secrets(config) {
        return Ok(environment.env);
    }
    let store = SecretStore::open(home)?;
    Ok(resolve_agent_environment(config, &store)?.env)
}
