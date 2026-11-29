use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::{
    AgentUpdateComponents, AgentUpdateOptions, AgentUpdateReport, AgentUpdateStepStatus,
    KEPT_HARNESS_SKIP_REASON, UpdateComponent, UpdateExecutionContext, UpdatePlanKind,
    choose_update_plan, help_output_contains_command, recorded_version_is_current,
    update_agent_for_config, update_component, update_components,
};
use crate::runtime::install::agent_registry::{RegistryCatalog, RegistryEntry};
use crate::runtime::process_runner::HostExec;
use crate::state::{
    INSTALLER_METHOD_APT, INSTALLER_METHOD_GITHUB, INSTALLER_METHOD_NATIVE, INSTALLER_METHOD_NPM,
    INSTALLER_METHOD_SHELL, INSTALLER_OPERATION_INSTALL, INSTALLER_OPERATION_UPDATE,
    INSTALLER_STATUS_KEPT, INSTALLER_STATUS_RAN, InstallerRun, InstallerRunInput, StateStore,
};

fn host(home: &std::path::Path) -> HostExec {
    HostExec::with_profile(home, crate::runtime::sandbox::SandboxProfile::default())
        .expect("host exec")
}

#[cfg(unix)]
#[test]
fn command_step_runs_with_null_stdin() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    // `cat` with inherited stdin would block until the daemon's stdin closes;
    // with a null stdin it sees immediate EOF and exits 0 within the timeout.
    let row = super::run_command_step_with_started_at(
        "harness",
        "native",
        crate::runtime::install::agent_installer::current_timestamp(),
        std::path::PathBuf::from("sh"),
        &["-c", "cat"],
        &super::CommandStepContext {
            host: &host(tempdir.path()),
            dest_dir: tempdir.path(),
            timeout: std::time::Duration::from_secs(5),
        },
    );
    assert_eq!(row.status, "ran");
    assert_eq!(row.exit_status, Some(0));
}

#[cfg(unix)]
#[test]
fn command_step_runs_in_the_host_exec_dir_with_the_runtime_home() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let home = tempdir.path().join("home");
    fs::create_dir(&home).expect("home");
    let host = host(&home);
    let row = super::run_command_step_with_started_at(
        "harness",
        "native",
        crate::runtime::install::agent_installer::current_timestamp(),
        std::path::PathBuf::from("/bin/sh"),
        &["-c", "printf '%s %s' \"$(pwd -P)\" \"$HOME\""],
        &super::CommandStepContext {
            host: &host,
            dest_dir: tempdir.path(),
            timeout: std::time::Duration::from_secs(5),
        },
    );
    assert_eq!(row.status, "ran", "{row:?}");
    let host_exec_dir = fs::canonicalize(host.cwd()).expect("canonical host-exec dir");
    assert_eq!(
        row.stdout,
        format!("{} {}", host_exec_dir.display(), home.display())
    );
}

#[test]
fn native_help_probe_matches_exact_subcommand_tokens() {
    assert!(help_output_contains_command(
        "Commands:\n  update\n",
        "update"
    ));
    assert!(help_output_contains_command("upgrade agent", "upgrade"));
    assert!(!help_output_contains_command("self-update", "update"));
    assert!(!help_output_contains_command("updated", "update"));
}

#[test]
fn update_plan_preserves_shell_install_as_native_update() {
    let registry = registry_with_shell_npm_and_apt();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", None);
    let component = harness_update_component(entry, &agent);
    let installed = installer_run_with_method(Some(INSTALLER_METHOD_SHELL));

    let plan = choose_update_plan(entry, &component, Some(&installed)).expect("plan");

    assert_eq!(plan.method, INSTALLER_METHOD_NATIVE);
    match plan.kind {
        UpdatePlanKind::Native { command } => assert_eq!(command, "shell-agent"),
        _ => panic!("expected native update plan"),
    }
}

#[test]
fn update_plan_reruns_shell_install_when_the_entry_declares_it() {
    let registry = shell_rerun_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", None);
    let component = harness_update_component(entry, &agent);
    let installed = installer_run_with_method(Some(INSTALLER_METHOD_SHELL));

    let plan = choose_update_plan(entry, &component, Some(&installed)).expect("plan");

    assert_eq!(plan.method, INSTALLER_METHOD_SHELL);
    assert!(matches!(plan.kind, UpdatePlanKind::InstallSet));
    let shell = plan.install.shell.as_ref().expect("shell install");
    assert_eq!(shell.creates, "shell-agent");
    // The rerun plan must not fall back to other declared paths.
    assert!(plan.install.npm.is_none());
    assert!(plan.install.github.is_none());
    assert!(plan.latest.is_none());
}

#[test]
fn update_plan_reruns_shell_install_after_a_native_update() {
    let registry = shell_rerun_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", None);
    let component = harness_update_component(entry, &agent);
    let installed = installer_run_with_method(Some(INSTALLER_METHOD_NATIVE));

    let plan = choose_update_plan(entry, &component, Some(&installed)).expect("plan");

    assert_eq!(plan.method, INSTALLER_METHOD_SHELL);
    assert!(matches!(plan.kind, UpdatePlanKind::InstallSet));
}

#[test]
fn a_native_row_at_the_latest_version_still_reruns_the_recipe() {
    let registry = shell_rerun_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", None);
    let component = harness_update_component(entry, &agent);
    let mut native = installer_run_with_method(Some(INSTALLER_METHOD_NATIVE));
    native.version = Some("1.5.2".to_owned());
    let mut shell = installer_run_with_method(Some(INSTALLER_METHOD_SHELL));
    shell.version = Some("1.5.2".to_owned());

    let plan = choose_update_plan(entry, &component, Some(&native)).expect("plan");

    assert!(!recorded_version_is_current(&plan, "v1.5.2", Some(&native)));
    assert!(recorded_version_is_current(&plan, "v1.5.2", Some(&shell)));
}

#[test]
fn update_plan_reruns_shell_install_without_a_recorded_method() {
    let registry = RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "fake"
name = "Fake"
kind = "native"
headless_compatible = true
support_doc = "docs/agents/fake.md"

[agents.harness]
id = "fake-agent"

[agents.harness.install.shell]
script = "true"
creates = "shell-agent"

[agents.harness.update]
shell_rerun = true
"#,
    )
    .expect("registry");
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", None);
    let component = harness_update_component(entry, &agent);
    let installed = installer_run_with_method(None);

    let plan = choose_update_plan(entry, &component, Some(&installed)).expect("plan");

    assert_eq!(plan.method, INSTALLER_METHOD_SHELL);
    assert!(matches!(plan.kind, UpdatePlanKind::InstallSet));
}

#[test]
fn update_components_skip_adapter_provided_harness() {
    let catalog = RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "sdk-backed"
name = "SDK Backed"
kind = "adapter"
headless_compatible = true
support_doc = "docs/agents/sdk-backed.md"

[agents.adapter]
id = "sdk-backed-acp"

[agents.adapter.install.npm]
package = "sdk-backed-acp"
creates = "sdk-backed-acp"

[agents.harness]
id = "sdk-agent-sdk"

[agents.harness.install]
provided_by = "adapter"
"#,
    )
    .expect("registry");
    let entry = catalog.lookup_required("sdk-backed").expect("entry");

    let agent = agent_config("sdk-backed", None);
    let components = update_components(entry, &agent, None).expect("components");

    assert_eq!(components.len(), 1);
    assert_eq!(components[0].step, "adapter");
    assert_eq!(components[0].command_id, "sdk-backed-acp");
}

#[test]
fn update_plan_uses_explicit_apt_metadata_before_derived_sources() {
    let registry = registry_with_shell_npm_and_apt();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", None);
    let component = harness_update_component(entry, &agent);
    let installed = installer_run_with_method(None);

    let plan = choose_update_plan(entry, &component, Some(&installed)).expect("plan");

    assert_eq!(plan.method, INSTALLER_METHOD_APT);
    match plan.kind {
        UpdatePlanKind::Apt(apt) => assert_eq!(apt.package, "fake-agent"),
        _ => panic!("expected apt update plan"),
    }
}

#[test]
fn native_update_runs_detected_update_subcommand() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let workspace = tempdir.path().join("workspace");
    let dest = tempdir.path().join("bin");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir_all(&dest).expect("dest");
    let marker = workspace.join("updated.txt");
    write_executable(
        &dest.join("fake-agent"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo 'Commands: update'; exit 0; fi\nif [ \"$1\" = \"update\" ]; then touch {}; exit 0; fi\nexit 2\n",
            marker.display()
        ),
    );

    let config = fake_config(&workspace);
    let registry = native_shell_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");

    let report = update_agent_for_config(
        &config,
        entry,
        &state,
        &host(tempdir.path()),
        &dest,
        None,
        AgentUpdateOptions::default(),
    )
    .expect("update");
    assert!(report.updated, "{report:?}");
    assert!(marker.exists());
    let rows = state
        .latest_successful_installer_runs_for_agent("fake")
        .expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].operation, INSTALLER_OPERATION_UPDATE);
    assert_eq!(rows[0].method.as_deref(), Some(INSTALLER_METHOD_NATIVE));
}

#[test]
fn native_update_publishes_running_row_while_executing() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let workspace = tempdir.path().join("workspace");
    let dest = tempdir.path().join("bin");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir_all(&dest).expect("dest");
    // The `update` subcommand blocks until released, so the `running` row can
    // be observed while the update is genuinely in flight.
    let proceed = tempdir.path().join("proceed");
    write_executable(
        &dest.join("fake-agent"),
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--help\" ]; then echo 'Commands: update'; exit 0; fi\nif [ \"$1\" = \"update\" ]; then for i in $(seq 1 400); do [ -f {} ] && break; sleep 0.05; done; exit 0; fi\nexit 2\n",
            proceed.display()
        ),
    );
    let config = fake_config(&workspace);
    let registry = native_shell_registry();
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");

    let worker = spawn_update_worker(&state, config, registry, &dest);
    let active = wait_for_active_run(&state, "fake");
    assert_eq!(active.step, "install");
    assert_eq!(active.operation, INSTALLER_OPERATION_UPDATE);
    assert_eq!(active.method.as_deref(), Some(INSTALLER_METHOD_NATIVE));
    assert!(active.finished_at.is_none());

    fs::write(&proceed, b"go").expect("release updater");
    let report = worker.join().expect("worker join").expect("update");
    assert!(report.updated, "{report:?}");
    assert_finalized_in_place(&state, "fake", &active);
}

#[test]
fn apt_update_publishes_running_row_while_executing() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let workspace = tempdir.path().join("workspace");
    let dest = tempdir.path().join("bin");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir_all(&dest).expect("dest");
    // A fake `apt-get` shadows the real one, since the step prepends the
    // managed bin dir to PATH.
    let proceed = tempdir.path().join("proceed");
    write_executable(
        &dest.join("apt-get"),
        &format!(
            "#!/bin/sh\nfor i in $(seq 1 400); do [ -f {} ] && break; sleep 0.05; done\nexit 0\n",
            proceed.display()
        ),
    );
    let config = fake_config(&workspace);
    let registry = registry_with_shell_npm_and_apt();
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");

    let worker = spawn_update_worker(&state, config, registry, &dest);
    let active = wait_for_active_run(&state, "fake");
    assert_eq!(active.step, "install");
    assert_eq!(active.operation, INSTALLER_OPERATION_UPDATE);
    assert_eq!(active.method.as_deref(), Some(INSTALLER_METHOD_APT));

    fs::write(&proceed, b"go").expect("release updater");
    let report = worker.join().expect("worker join").expect("update");
    assert!(report.updated, "{report:?}");
    assert_finalized_in_place(&state, "fake", &active);
}

#[test]
fn native_probe_failure_detail_includes_status_exit_and_output() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let command_path = tempdir.path().join("fake-agent");
    fs::write(
        &command_path,
        "#!/bin/sh\necho 'Commands: doctor'\nexit 3\n",
    )
    .expect("fake command");
    let mut permissions = fs::metadata(&command_path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&command_path, permissions).expect("chmod");

    let failure =
        super::probe_native_update_subcommand(&command_path, &host(tempdir.path()), tempdir.path())
            .expect_err("probe should fail");

    assert!(failure.command_ran);
    let detail = failure.detail;
    assert!(detail.contains("`--help`"), "{detail}");
    assert!(detail.contains("`help`"), "{detail}");
    assert!(detail.contains("status failed"), "{detail}");
    assert!(detail.contains("exit 3"), "{detail}");
    assert!(detail.contains("Commands: doctor"), "{detail}");
}

#[test]
fn native_probe_spawn_error_is_visible_in_detail() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let command_path = tempdir.path().join("fake-agent");
    // Not executable, so the spawn itself fails rather than the command.
    fs::write(&command_path, "#!/bin/sh\nexit 0\n").expect("fake command");

    let failure =
        super::probe_native_update_subcommand(&command_path, &host(tempdir.path()), tempdir.path())
            .expect_err("probe should fail");

    assert!(!failure.command_ran);
    let detail = failure.detail;
    assert!(detail.contains("status error"), "{detail}");
    assert!(detail.contains("exit none"), "{detail}");
}

#[test]
fn update_plan_honors_harness_version_pin() {
    let registry = registry_with_github_and_npm();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", Some("v1.2.3"));
    let component = harness_update_component(entry, &agent);
    // A recorded npm install would normally pick the npm plan; the pin must win.
    let installed = installer_run_with_method(Some(INSTALLER_METHOD_NPM));

    let plan = choose_update_plan(entry, &component, Some(&installed)).expect("plan");

    assert_eq!(plan.method, INSTALLER_METHOD_GITHUB);
    assert_eq!(plan.latest.as_deref(), Some("v1.2.3"));
}

#[test]
fn update_plan_reports_up_to_date_at_pin() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");
    let registry = registry_with_github_and_npm();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", Some("v1.2.3"));
    let component = harness_update_component(entry, &agent);
    let mut installed = installer_run_with_method(Some(INSTALLER_METHOD_GITHUB));
    installed.version = Some("1.2.3".to_owned());
    let host = host(tempdir.path());
    let context = UpdateExecutionContext {
        host: &host,
        dest_dir: tempdir.path(),
        state: &state,
        log_base: None,
        force: false,
    };

    let report =
        update_component(&agent, entry, &component, Some(&installed), &context).expect("report");

    assert_eq!(report.status, AgentUpdateStepStatus::UpToDate);
    assert_eq!(report.latest.as_deref(), Some("v1.2.3"));
    assert_eq!(report.installed.as_deref(), Some("1.2.3"));
}

#[test]
fn update_plan_takes_the_npm_lane_for_a_pin_without_a_github_lane() {
    let registry = npm_only_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", Some("v1.2.3"));
    let component = harness_update_component(entry, &agent);
    let installed = installer_run_with_method(Some(INSTALLER_METHOD_NPM));

    // A registry lookup would fail offline, so a plan here proves the pin skipped it.
    let plan = choose_update_plan(entry, &component, Some(&installed)).expect("plan");

    assert_eq!(plan.method, INSTALLER_METHOD_NPM);
    assert_eq!(plan.latest.as_deref(), Some("1.2.3"));
    assert!(plan.install.npm.is_some());
    assert!(plan.install.github.is_none());
}

#[test]
fn update_plan_reports_up_to_date_at_an_npm_pin() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");
    let registry = npm_only_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let agent = agent_config("fake", Some("v1.2.3"));
    let component = harness_update_component(entry, &agent);
    let mut installed = installer_run_with_method(Some(INSTALLER_METHOD_NPM));
    installed.version = Some("1.2.3".to_owned());
    let host = host(tempdir.path());
    let context = UpdateExecutionContext {
        host: &host,
        dest_dir: tempdir.path(),
        state: &state,
        log_base: None,
        force: false,
    };

    let report =
        update_component(&agent, entry, &component, Some(&installed), &context).expect("report");

    assert_eq!(report.status, AgentUpdateStepStatus::UpToDate);
    assert_eq!(report.method.as_deref(), Some(INSTALLER_METHOD_NPM));
    assert_eq!(report.latest.as_deref(), Some("1.2.3"));
    assert_eq!(report.installed.as_deref(), Some("1.2.3"));
}

#[test]
fn update_skips_a_kept_agent_cli_even_when_forced() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let workspace = tempdir.path().join("workspace");
    let dest = tempdir.path().join("bin");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir_all(&dest).expect("dest");
    let config = fake_config(&workspace);
    let registry = native_shell_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");
    // An older acp-stack install of the same step must not resurface once the CLI is kept.
    append_install_row(&state, INSTALLER_STATUS_RAN, "1.0.0");
    append_install_row(&state, INSTALLER_STATUS_KEPT, "9.9.9");

    let report = update_agent_for_config(
        &config,
        entry,
        &state,
        &host(tempdir.path()),
        &dest,
        None,
        AgentUpdateOptions {
            force: true,
            ..AgentUpdateOptions::default()
        },
    )
    .expect("update");

    assert!(!report.updated, "{report:?}");
    assert_eq!(report.steps.len(), 1, "{report:?}");
    let step = &report.steps[0];
    assert_eq!(step.step, "install");
    assert_eq!(step.status, AgentUpdateStepStatus::Skipped);
    assert_eq!(step.method, None);
    assert_eq!(step.installed.as_deref(), Some("9.9.9"));
    assert_eq!(step.message.as_deref(), Some(KEPT_HARNESS_SKIP_REASON));
    let rows = state
        .query_installer_runs_filtered(Some("fake"), 10)
        .expect("history");
    assert_eq!(rows.len(), 2, "a skipped kept CLI writes no update row");
}

#[test]
fn a_requested_version_fails_a_shell_only_step() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let workspace = tempdir.path().join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let registry = native_shell_registry();
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");
    let options = AgentUpdateOptions {
        components: Some(targets(
            serde_json::json!({ "harness": { "version": "v1.2.3" } }),
        )),
        ..AgentUpdateOptions::default()
    };

    let report = update_agent_for_config(
        &fake_config(&workspace),
        registry.lookup_required("fake").expect("entry"),
        &state,
        &host(tempdir.path()),
        tempdir.path(),
        None,
        options,
    )
    .expect("update");

    let step = &report.steps[0];
    assert_eq!(step.status, AgentUpdateStepStatus::Failed, "{report:?}");
    assert_eq!(step.method.as_deref(), Some(INSTALLER_METHOD_SHELL));
    assert!(
        step.message
            .as_deref()
            .is_some_and(|message| message.contains("via shell"))
    );
}

#[test]
fn update_components_apply_the_config_pin_and_requested_versions() {
    let catalog = RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "pinned"
name = "Pinned"
kind = "adapter"
headless_compatible = true
support_doc = "docs/agents/pinned.md"
github = "https://github.com/example/pinned"

[agents.adapter]
id = "pinned-acp"

[agents.adapter.install.npm]
package = "pinned-acp"
creates = "pinned-acp"

[agents.harness]
id = "pinned-agent"

[agents.harness.install.github]
asset_pattern = "pinned-{arch}.tar.gz"
archive = "tar.gz"
binary_name = "pinned-agent"

[agents.harness.install.github.arch]
x86_64 = "x64"
aarch64 = "arm64"
"#,
    )
    .expect("registry");
    let entry = catalog.lookup_required("pinned").expect("entry");
    let agent = agent_config("pinned", Some("v9.9.9"));

    let components = update_components(entry, &agent, None).expect("components");

    assert_eq!(components.len(), 2);
    assert_eq!(components[0].step, "harness");
    assert_eq!(components[0].version_pin, Some("v9.9.9"));
    assert_eq!(components[1].step, "adapter");
    assert_eq!(components[1].version_pin, None);

    // Naming only the adapter drops the harness; its version skips the npm lookup.
    let targets = targets(serde_json::json!({ "adapter": { "version": "v1.2.3" } }));
    let components = update_components(entry, &agent, Some(&targets)).expect("components");
    assert_eq!(components.len(), 1);
    let plan = choose_update_plan(entry, &components[0], None).expect("plan");
    assert_eq!(plan.method, INSTALLER_METHOD_NPM);
    assert_eq!(plan.latest.as_deref(), Some("1.2.3"));
}

#[test]
fn a_given_harness_archive_installs_its_bundle_and_records_the_version() {
    let home = tempfile::tempdir().expect("tempdir");
    let bundle = tar_gz(&[
        ("pi/pi", b"#!/bin/sh\n", 0o755),
        ("pi/package.json", b"{}", 0o600),
    ]);
    let server = serve_archive(bundle.clone());
    let archive = archive_body(&server, &bundle);

    let (report, state) = update_pi(
        home.path(),
        serde_json::json!({ "harness": { "version": "v1.7.0", "archive": archive } }),
    );

    assert_eq!(
        report.steps[0].status,
        AgentUpdateStepStatus::Updated,
        "{report:?}"
    );
    let release =
        crate::runtime::install::managed_bundles_dir(home.path()).join("pi/releases/v1.7.0");
    let link = fs::read_link(home.path().join("bin/pi")).expect("link");
    assert_eq!(link, release.join("pi/pi"));
    let mode =
        |path: std::path::PathBuf| fs::metadata(path).expect("stat").permissions().mode() & 0o777;
    assert_eq!(mode(release.clone()), 0o755);
    assert_eq!(mode(release.join("pi/package.json")), 0o644);
    let rows = state
        .latest_successful_installer_runs_for_agent("pi")
        .expect("rows");
    let row = rows
        .iter()
        .find(|row| row.step == "harness")
        .expect("harness row");
    assert_eq!(row.method.as_deref(), Some(INSTALLER_METHOD_GITHUB));
    assert_eq!(row.version.as_deref(), Some("v1.7.0"));
}

#[test]
fn a_given_archive_with_the_wrong_sha256_installs_nothing() {
    let home = tempfile::tempdir().expect("tempdir");
    let bundle = tar_gz(&[("pi/pi", b"#!/bin/sh\n", 0o755)]);
    let server = serve_archive(bundle.clone());
    let mut archive = archive_body(&server, &bundle);
    archive["sha256"] = serde_json::Value::from("0".repeat(64));

    let (report, _state) = update_pi(
        home.path(),
        serde_json::json!({ "harness": { "version": "v1.7.0", "archive": archive } }),
    );

    let step = &report.steps[0];
    assert_eq!(step.status, AgentUpdateStepStatus::Failed, "{report:?}");
    let message = step.message.as_deref().unwrap_or_default();
    assert!(message.contains("failed verification"), "{message}");
    assert!(!message.contains("presigned-secret"), "{message}");
    assert!(fs::symlink_metadata(home.path().join("bin/pi")).is_err());
    assert!(!crate::runtime::install::managed_bundles_dir(home.path()).exists());
}

#[test]
fn a_given_adapter_archive_installs_its_single_file() {
    let home = tempfile::tempdir().expect("tempdir");
    let bundle = tar_gz(&[("pi-acp", b"#!/bin/sh\n", 0o755)]);
    let server = serve_archive(bundle.clone());
    let archive = archive_body(&server, &bundle);

    let (report, state) = update_pi(
        home.path(),
        serde_json::json!({ "adapter": { "version": "v0.1.18", "archive": archive } }),
    );

    assert_eq!(
        report.steps[0].status,
        AgentUpdateStepStatus::Updated,
        "{report:?}"
    );
    let adapter = home.path().join("bin/pi-acp");
    assert!(fs::symlink_metadata(&adapter).expect("adapter").is_file());
    assert_eq!(fs::read(&adapter).expect("read"), b"#!/bin/sh\n");
    let rows = state
        .latest_successful_installer_runs_for_agent("pi")
        .expect("rows");
    let row = rows
        .iter()
        .find(|row| row.step == "adapter")
        .expect("adapter row");
    assert_eq!(row.version.as_deref(), Some("v0.1.18"));
}

/// Runs an update of the catalog's `pi` Agent, whose harness and adapter both have archive lanes.
fn update_pi(
    home: &std::path::Path,
    components: serde_json::Value,
) -> (AgentUpdateReport, StateStore) {
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace");
    let mut config = fake_config(&workspace);
    config.agent.id = "pi".to_owned();
    config.agent.command = "pi-acp".to_owned();
    let registry = RegistryCatalog::load_embedded().expect("catalog");
    let state = StateStore::open(home.join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");
    let report = update_agent_for_config(
        &config,
        registry.lookup_required("pi").expect("pi entry"),
        &state,
        &host(home),
        &home.join("bin"),
        None,
        AgentUpdateOptions {
            components: Some(targets(components)),
            ..AgentUpdateOptions::default()
        },
    )
    .expect("update");
    (report, state)
}

pub(crate) fn serve_archive(bytes: Vec<u8>) -> crate::http_client::test_server::TestServer {
    let router = axum::Router::new().route(
        "/archive.tar.gz",
        axum::routing::get(move || std::future::ready(bytes.clone())),
    );
    crate::http_client::test_server::spawn(router)
}

/// The request's `archive` object, with a query standing in for a presigned signature.
pub(crate) fn archive_body(
    server: &crate::http_client::test_server::TestServer,
    bytes: &[u8],
) -> serde_json::Value {
    use sha2::Digest;
    serde_json::json!({
        "url": server.url("/archive.tar.gz?X-Amz-Signature=presigned-secret"),
        "sha256": format!("{:x}", sha2::Sha256::digest(bytes)),
        "byte_size": bytes.len(),
    })
}

pub(crate) fn tar_gz(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (path, payload, mode) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(*mode);
        header.set_cksum();
        builder
            .append_data(&mut header, path, *payload)
            .expect("tar entry");
    }
    let encoder = builder.into_inner().expect("tar");
    encoder.finish().expect("gzip")
}

fn targets(value: serde_json::Value) -> AgentUpdateComponents {
    serde_json::from_value(value).expect("update targets")
}

fn npm_only_registry() -> RegistryCatalog {
    RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "fake"
name = "Fake"
kind = "native"
headless_compatible = true
support_doc = "docs/agents/fake.md"

[agents.harness]
id = "fake-agent"

[agents.harness.install.npm]
package = "@example/fake-agent"
creates = "fake-agent"
"#,
    )
    .expect("registry")
}

fn append_install_row(state: &StateStore, status: &str, version: &str) {
    state
        .append_installer_run(InstallerRunInput {
            agent_id: "fake",
            started_at: "2026-01-01T00:00:00Z",
            finished_at: Some("2026-01-01T00:00:01Z"),
            status,
            stdout: "",
            stderr: "",
            exit_status: Some(0),
            step: "install",
            version: Some(version),
            operation: INSTALLER_OPERATION_INSTALL,
            method: (status == INSTALLER_STATUS_RAN).then_some(INSTALLER_METHOD_SHELL),
            log_dir: None,
            apply_run_id: None,
            path: None,
            sha256: None,
        })
        .expect("installer row");
}

fn registry_with_github_and_npm() -> RegistryCatalog {
    RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "fake"
name = "Fake"
kind = "native"
headless_compatible = true
support_doc = "docs/agents/fake.md"
github = "https://github.com/example/fake"

[agents.harness]
id = "fake-agent"

[agents.harness.install.npm]
package = "@example/fake-agent"
creates = "fake-agent"

[agents.harness.install.github]
asset_pattern = "fake-{arch}.tar.gz"
archive = "tar.gz"
binary_name = "fake-agent"

[agents.harness.install.github.arch]
x86_64 = "x64"
aarch64 = "arm64"
"#,
    )
    .expect("registry")
}

#[test]
fn adapter_override_components_use_operator_adapter_spec() {
    let registry = native_shell_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let mut agent = agent_config("fake", None);
    agent.adapter_override = Some(crate::config::AgentAdapterOverrideConfig {
        command: "fake-acp".to_owned(),
        args: Vec::new(),
        github: None,
        install: crate::config::AgentAdapterOverrideInstall {
            shell: None,
            npm: Some(crate::config::AgentAdapterOverrideNpmInstall {
                package: "@example/fake-acp".to_owned(),
                creates: "fake-acp".to_owned(),
            }),
            github: None,
        },
        update: Default::default(),
    });

    let effective =
        crate::runtime::install::agent_registry::effective_registry_entry(entry, &agent)
            .expect("effective entry");
    let components = update_components(effective.as_ref(), &agent, None).expect("components");

    assert_eq!(components.len(), 2);
    assert_eq!(components[0].step, "harness");
    assert_eq!(components[0].command_id, "fake-agent");
    assert_eq!(components[1].step, "adapter");
    assert_eq!(components[1].command_id, "fake-acp");
    assert_eq!(
        components[1]
            .install
            .npm
            .as_ref()
            .map(|npm| npm.package.as_str()),
        Some("@example/fake-acp")
    );
}

#[test]
fn adapter_override_shell_only_step_is_skipped_by_update() {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let workspace = tempdir.path().join("workspace");
    let dest = tempdir.path().join("bin");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir_all(&dest).expect("dest");
    // Satisfy the harness shell-rerun postcheck so the adapter verdict is isolated.
    write_executable(&dest.join("shell-agent"), "#!/bin/sh\nexit 0\n");

    let mut config = fake_config(&workspace);
    config.agent.adapter_override = Some(crate::config::AgentAdapterOverrideConfig {
        command: "fake-acp".to_owned(),
        args: Vec::new(),
        github: None,
        install: crate::config::AgentAdapterOverrideInstall {
            shell: Some(crate::config::AgentAdapterOverrideShellInstall {
                script: "true".to_owned(),
                creates: "fake-acp".to_owned(),
                required_tools: Vec::new(),
                timeout_secs: None,
            }),
            npm: None,
            github: None,
        },
        update: Default::default(),
    });
    // Shell-only harness with shell_rerun keeps this offline; the npm-carrying
    // fixtures would hit the live registry.
    let registry = RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "fake"
name = "Fake"
kind = "native"
headless_compatible = true
support_doc = "docs/agents/fake.md"

[agents.harness]
id = "fake-agent"

[agents.harness.install.shell]
script = "true"
creates = "shell-agent"

[agents.harness.update]
shell_rerun = true
"#,
    )
    .expect("registry");
    let entry = registry.lookup_required("fake").expect("entry");
    let state = StateStore::open(tempdir.path().join("state.sqlite")).expect("state");
    state.migrate().expect("migrate");

    let report = update_agent_for_config(
        &config,
        entry,
        &state,
        &host(tempdir.path()),
        &dest,
        None,
        AgentUpdateOptions::default(),
    )
    .expect("update");

    let adapter_step = report
        .steps
        .iter()
        .find(|step| step.step == "adapter")
        .expect("adapter step reported");
    assert_eq!(adapter_step.status, AgentUpdateStepStatus::Skipped);
    assert!(
        adapter_step
            .message
            .as_deref()
            .is_some_and(|message| message.contains("shell_rerun")),
        "{adapter_step:?}"
    );
}

#[test]
fn adapter_override_shell_rerun_opts_into_recipe_rerun() {
    let registry = native_shell_registry();
    let entry = registry.lookup_required("fake").expect("entry");
    let mut agent = agent_config("fake", None);
    agent.adapter_override = Some(crate::config::AgentAdapterOverrideConfig {
        command: "fake-acp".to_owned(),
        args: Vec::new(),
        github: None,
        install: crate::config::AgentAdapterOverrideInstall {
            shell: Some(crate::config::AgentAdapterOverrideShellInstall {
                script: "true".to_owned(),
                creates: "fake-acp".to_owned(),
                required_tools: Vec::new(),
                timeout_secs: None,
            }),
            npm: None,
            github: None,
        },
        update: crate::config::AgentAdapterOverrideUpdate { shell_rerun: true },
    });

    let effective =
        crate::runtime::install::agent_registry::effective_registry_entry(entry, &agent)
            .expect("effective entry");
    let components = update_components(effective.as_ref(), &agent, None).expect("components");
    let adapter = components
        .iter()
        .find(|component| component.step == "adapter")
        .expect("adapter component");
    let installed = installer_run_with_method(Some(INSTALLER_METHOD_SHELL));

    let plan = choose_update_plan(effective.as_ref(), adapter, Some(&installed)).expect("plan");
    assert_eq!(plan.method, INSTALLER_METHOD_SHELL);
    assert!(matches!(plan.kind, UpdatePlanKind::InstallSet));
}

fn registry_with_shell_npm_and_apt() -> RegistryCatalog {
    RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "fake"
name = "Fake"
kind = "native"
headless_compatible = true
support_doc = "docs/agents/fake.md"

[agents.harness]
id = "fake-agent"

[agents.harness.install.shell]
script = "true"
creates = "shell-agent"

[agents.harness.install.npm]
package = "@example/fake-agent"
creates = "npm-agent"

[agents.harness.update.apt]
package = "fake-agent"
"#,
    )
    .expect("registry")
}

fn shell_rerun_registry() -> RegistryCatalog {
    RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "fake"
name = "Fake"
kind = "native"
headless_compatible = true
support_doc = "docs/agents/fake.md"

[agents.harness]
id = "fake-agent"

[agents.harness.install.shell]
script = "true"
creates = "shell-agent"

[agents.harness.install.npm]
package = "@example/fake-agent"
creates = "npm-agent"

[agents.harness.update]
shell_rerun = true
"#,
    )
    .expect("registry")
}

fn native_shell_registry() -> RegistryCatalog {
    RegistryCatalog::from_toml(
        r#"
[[agents]]
id = "fake"
name = "Fake"
kind = "native"
headless_compatible = true
support_doc = "docs/agents/fake.md"

[agents.harness]
id = "fake-agent"

[agents.harness.install.shell]
script = "true"
creates = "fake-agent"
"#,
    )
    .expect("registry")
}

fn write_executable(path: &std::path::Path, body: &str) {
    fs::write(path, body).expect("write executable");
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("chmod");
}

fn fake_config(workspace: &std::path::Path) -> crate::config::Config {
    let config_text = format!(
        r#"
config_version = 1

[api]
bind = "127.0.0.1:7700"
max_request_bytes = 1048576

[security.http]
max_request_bytes = 1048576
rate_limit_per_minute = 60
burst = 10
auth_failures_per_minute = 5
auth_block_duration = "5m"
trust_proxy_headers = false

[workspace]
root = "{}"
uploads = "{}/uploads"
default_shell = "/bin/sh"
runtime_user = "acp"
max_file_bytes = 1048576

[logging]
level = "info"
local_retention_days = 7

[agent]
id = "fake"
name = "Fake"
command = "fake-agent"
args = []
restart = "never"
"#,
        workspace.display(),
        workspace.display()
    );
    crate::config::load_config_from_str(&config_text).expect("config")
}

// A rusqlite connection is `!Sync`, so the observing test needs its own
// connection separate from the worker thread's.
fn spawn_update_worker(
    state: &StateStore,
    config: crate::config::Config,
    registry: RegistryCatalog,
    dest: &std::path::Path,
) -> std::thread::JoinHandle<crate::error::Result<AgentUpdateReport>> {
    let state_path = state.path().to_path_buf();
    let dest = dest.to_path_buf();
    std::thread::spawn(move || {
        let worker_state = StateStore::open(&state_path).expect("worker state");
        let entry = registry.lookup_required("fake").expect("entry");
        update_agent_for_config(
            &config,
            entry,
            &worker_state,
            &host(&dest),
            &dest,
            None,
            AgentUpdateOptions::default(),
        )
    })
}

fn wait_for_active_run(state: &StateStore, agent: &str) -> InstallerRun {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let active = state
            .query_active_installer_runs(Some(agent))
            .expect("active query");
        if let Some(run) = active.into_iter().next() {
            return run;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "running row never appeared while the update was blocked"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn assert_finalized_in_place(state: &StateStore, agent: &str, active: &InstallerRun) {
    let runs = state
        .query_installer_runs_filtered(Some(agent), 10)
        .expect("history");
    assert_eq!(
        runs.len(),
        1,
        "the running row must be finalized in place, not duplicated"
    );
    assert_eq!(runs[0].id, active.id);
    assert_eq!(runs[0].status, "ran");
    assert!(runs[0].finished_at.is_some());
    assert!(
        state
            .query_active_installer_runs(None)
            .expect("active query")
            .is_empty()
    );
}

fn harness_update_component<'a>(
    entry: &'a RegistryEntry,
    agent: &'a crate::config::AgentConfig,
) -> UpdateComponent<'a> {
    let harness = entry.harness.as_ref().expect("harness");
    UpdateComponent {
        step: "install",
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

fn agent_config(id: &str, harness_version: Option<&str>) -> crate::config::AgentConfig {
    crate::config::AgentConfig {
        id: id.to_owned(),
        name: id.to_owned(),
        command: id.to_owned(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        expected_sha256: None,
        restart: "never".to_owned(),
        mode: None,
        model: None,
        effort: None,
        config_options: Default::default(),
        harness_version: harness_version.map(str::to_owned),
        adapter: None,
        adapter_override: None,
        provider: None,
        providers: None,
        subagent: None,
        auto_update: None,
        install: None,
    }
}

fn installer_run_with_method(method: Option<&str>) -> InstallerRun {
    InstallerRun {
        id: "run".to_owned(),
        agent_id: Some("fake".to_owned()),
        started_at: "2026-01-01T00:00:00Z".to_owned(),
        finished_at: Some("2026-01-01T00:00:01Z".to_owned()),
        status: "ran".to_owned(),
        stdout: String::new(),
        stderr: String::new(),
        exit_status: Some(0),
        step: "install".to_owned(),
        version: None,
        operation: INSTALLER_OPERATION_INSTALL.to_owned(),
        method: method.map(str::to_owned),
        log_dir: None,
        apply_run_id: None,
        path: None,
        sha256: None,
    }
}
