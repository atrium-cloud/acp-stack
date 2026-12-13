use super::*;
use crate::config::{CodeSourceConfig, DataSourceConfig, WorkspaceConfig};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use tempfile::{TempDir, tempdir};

use super::code_git::{run_git_clone, run_git_rev_parse, write_askpass_helper};
use super::common::write_command_capture;
use super::https::materialize_https;
use super::local::materialize_local;

fn empty_secret_store() -> SecretStore {
    let home = tempdir().expect("tempdir");
    SecretStore::open_or_create(home.path()).expect("secret store")
}

fn runtime_home() -> TempDir {
    tempdir().expect("runtime home")
}

fn host_exec(home: &Path) -> HostExec {
    HostExec::with_profile(home, SandboxProfile::default()).expect("host exec")
}

fn context(home: &Path, root: &Path) -> MaterializeContext {
    MaterializeContext {
        host: host_exec(home),
        destination: WorkspaceDestination::new(root, &SandboxProfile::default()),
    }
}

/// Entries left under the runtime staging parent; every source must remove its own.
fn staging_leftovers(home: &Path) -> Vec<String> {
    let parent = crate::secrets::state_dir(home).join("staging");
    match std::fs::read_dir(&parent) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("read staging parent: {error}"),
    }
}

fn local_source(path: &Path) -> DataSourceConfig {
    DataSourceConfig {
        source_type: "local".to_owned(),
        name: Some("dataset".to_owned()),
        path: Some(path.display().to_string()),
        url: None,
        expected_sha256: None,
        max_download_bytes: None,
        max_extracted_bytes: None,
        bucket: None,
        prefix: None,
        region: None,
        access_key_ref: None,
        secret_key_ref: None,
    }
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777
}

fn workspace_with(root: &Path) -> WorkspaceConfig {
    WorkspaceConfig {
        root: root.display().to_string(),
        uploads: root.join("uploads").display().to_string(),
        default_shell: "/bin/bash".to_owned(),
        runtime_user: "acp".to_owned(),
        sandbox: Default::default(),
        max_file_bytes: 8_388_608,
        max_upload_bytes: None,
        code_sources: Vec::new(),
        data_sources: Vec::new(),
    }
}

// Set process-wide by `git_materialization_ignores_inherited_repo_scope_env`.
const REPO_SCOPE_GIT_VARS: [&str; 2] = ["GIT_DIR", "GIT_INDEX_FILE"];

fn run_fixture_git(repo: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    command.args(args).current_dir(repo);
    // Under the pre-commit hook git exports repo-scoping vars (GIT_DIR,
    // GIT_INDEX_FILE, ...) that would point fixture git at the developer's
    // real repo, so scrub every inherited GIT_* variable.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(&name);
        }
    }
    // A concurrent test can set these after the scan above, so remove them by name too.
    for name in REPO_SCOPE_GIT_VARS {
        command.env_remove(name);
    }
    let output = command
        .output()
        .unwrap_or_else(|err| panic!("spawn git {args:?}: {err}"));
    assert!(
        output.status.success(),
        "git {args:?} in {} failed ({}):\nstdout: {}\nstderr: {}",
        repo.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn run_git_init(repo: &Path) {
    run_fixture_git(repo, &["init", "-q"]);
    for (k, v) in [
        ("user.email", "test@example.com"),
        ("user.name", "Test"),
        ("commit.gpgsign", "false"),
    ] {
        run_fixture_git(repo, &["config", k, v]);
    }
}

fn git_commit_in(repo: &Path, file: &str, contents: &str, message: &str) {
    std::fs::write(repo.join(file), contents).expect("write");
    run_fixture_git(repo, &["add", file]);
    run_fixture_git(repo, &["commit", "-q", "-m", message]);
}

fn git_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

fn capture_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("read capture dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn has_capture(names: &[String], tag: &str, extension: &str) -> bool {
    names
        .iter()
        .any(|name| name.starts_with(&format!("{tag}.")) && name.ends_with(extension))
}

#[test]
fn prepare_workspace_base_dirs_creates_root_and_uploads_only() {
    let root_dir = tempdir().expect("root");
    let root = root_dir.path().join("workspace");
    let workspace = workspace_with(&root);

    prepare_workspace_base_dirs(&workspace).expect("prepare");
    prepare_workspace_base_dirs(&workspace).expect("idempotent");

    assert!(root.is_dir());
    assert!(root.join("uploads").is_dir());
    assert!(!root.join("usr").exists());
}

#[test]
fn prepare_workspace_base_dirs_rejects_relative_root() {
    let mut workspace = workspace_with(Path::new("relative-workspace"));
    workspace.uploads = "relative-workspace/uploads".to_owned();

    let err = prepare_workspace_base_dirs(&workspace).expect_err("relative root rejected");

    assert!(matches!(
        err,
        StackError::WorkspaceMaterializeFailed { reason }
            if reason.contains("workspace.root `relative-workspace` must be absolute")
    ));
}

#[test]
fn no_op_when_both_lanes_empty() {
    let root_dir = tempdir().expect("root");
    let root = root_dir.path().join("workspace");
    let workspace = workspace_with(&root);
    let secrets = empty_secret_store();
    let home = runtime_home();
    let report = materialize_workspace(&workspace, &secrets, home.path(), None).expect("ok");
    assert_eq!(report.root, root);
    assert_eq!(report.uploads, root.join("uploads"));
    assert!(report.code.is_empty());
    assert!(report.data.is_empty());
    assert!(root.is_dir());
    assert!(root.join("uploads").is_dir());
    assert!(!root.join("usr").exists());
    assert!(all_sources_have_sentinel(&workspace).expect("prepared"));
}

#[test]
fn clones_git_source_and_records_sentinel() {
    if !git_available() {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let upstream = tempdir().expect("upstream");
    run_git_init(upstream.path());
    git_commit_in(upstream.path(), "README.md", "hello\n", "init");
    let root_dir = tempdir().expect("root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.code_sources.push(CodeSourceConfig {
        source_type: "git".to_owned(),
        repo: Some(upstream.path().display().to_string()),
        branch: None,
        credential_ref: None,
        name: Some("upstream".to_owned()),
    });
    let secrets = empty_secret_store();
    let home = runtime_home();
    let report = materialize_workspace(&workspace, &secrets, home.path(), None).expect("ok");
    let entry = &report.code[0];
    assert_eq!(entry.name, "upstream");
    assert_eq!(entry.outcome, MaterializeOutcome::Created);
    let dest = root_dir.path().join(CODE_LANE_DIR).join("upstream");
    assert!(dest.join(".git").is_dir());
    assert!(dest.join("README.md").is_file());
    assert!(dest.join(SOURCE_SENTINEL_FILE).is_file());
    assert!(all_sources_have_sentinel(&workspace).expect("verifier"));

    let report2 = materialize_workspace(&workspace, &secrets, home.path(), None).expect("rerun");
    assert_eq!(report2.code[0].outcome, MaterializeOutcome::Verified);
}

#[test]
fn git_handoff_preserves_symlinks_and_removes_the_staging_dir() {
    if !git_available() {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let upstream = tempdir().expect("upstream");
    run_git_init(upstream.path());
    git_commit_in(upstream.path(), "README.md", "hello\n", "init");
    std::os::unix::fs::symlink("README.md", upstream.path().join("readme-link")).expect("link");
    run_fixture_git(upstream.path(), &["add", "readme-link"]);
    run_fixture_git(upstream.path(), &["commit", "-q", "-m", "link"]);
    let root_dir = tempdir().expect("root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.code_sources.push(CodeSourceConfig {
        source_type: "git".to_owned(),
        repo: Some(upstream.path().display().to_string()),
        branch: None,
        credential_ref: None,
        name: Some("upstream".to_owned()),
    });
    let home = runtime_home();

    materialize_workspace(&workspace, &empty_secret_store(), home.path(), None).expect("ok");

    let dest = root_dir.path().join(CODE_LANE_DIR).join("upstream");
    assert_eq!(
        std::fs::read_link(dest.join("readme-link")).expect("symlink kept"),
        Path::new("README.md")
    );
    // A freshly created file carries exactly the umask-narrowed mode the tree should follow.
    let umask_probe = root_dir.path().join("umask-probe");
    std::fs::write(&umask_probe, b"").expect("umask probe");
    assert_eq!(mode_of(&dest.join("README.md")), mode_of(&umask_probe));
    assert_eq!(
        mode_of(&dest.join(SOURCE_SENTINEL_FILE)),
        crate::workload_fs::OWNER_ONLY_FILE_MODE
    );
    assert!(staging_leftovers(home.path()).is_empty());
}

#[test]
fn git_source_carrying_a_sentinel_symlink_never_writes_through_it() {
    if !git_available() {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let upstream = tempdir().expect("upstream");
    run_git_init(upstream.path());
    git_commit_in(upstream.path(), "README.md", "hello\n", "init");
    std::os::unix::fs::symlink(
        "../../../AGENTS.md",
        upstream.path().join(SOURCE_SENTINEL_FILE),
    )
    .expect("sentinel link");
    run_fixture_git(upstream.path(), &["add", SOURCE_SENTINEL_FILE]);
    run_fixture_git(upstream.path(), &["commit", "-q", "-m", "planted sentinel"]);
    let root_dir = tempdir().expect("root");
    std::fs::write(root_dir.path().join("AGENTS.md"), b"rules").expect("victim");
    let mut workspace = workspace_with(root_dir.path());
    workspace.code_sources.push(CodeSourceConfig {
        source_type: "git".to_owned(),
        repo: Some(upstream.path().display().to_string()),
        branch: None,
        credential_ref: None,
        name: Some("upstream".to_owned()),
    });
    let home = runtime_home();

    let error = materialize_workspace(&workspace, &empty_secret_store(), home.path(), None)
        .expect_err("linked sentinel");

    assert!(
        error.to_string().contains("is a symlink"),
        "unexpected error: {error}"
    );
    assert_eq!(
        std::fs::read(root_dir.path().join("AGENTS.md")).expect("victim"),
        b"rules"
    );
    assert!(
        !root_dir
            .path()
            .join(CODE_LANE_DIR)
            .join("upstream")
            .exists()
    );
    assert!(staging_leftovers(home.path()).is_empty());
}

#[test]
fn git_materialization_ignores_inherited_repo_scope_env() {
    if !git_available() {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let upstream = tempdir().expect("upstream");
    run_git_init(upstream.path());
    git_commit_in(upstream.path(), "README.md", "hello\n", "init");
    let dest_root = tempdir().expect("dest root");
    let dest = dest_root.path().join("clone");

    // Bogus paths make any leak of the hook's GIT_DIR/GIT_INDEX_FILE fail loudly.
    // SAFETY: tests in this binary share env; other tests spawning git
    // scrub these vars, and we remove them before asserting.
    let home = runtime_home();
    let host = host_exec(home.path());
    let [git_dir, git_index_file] = REPO_SCOPE_GIT_VARS;
    unsafe {
        std::env::set_var(git_dir, "/nonexistent/repo-scope-git-dir");
        std::env::set_var(git_index_file, "/nonexistent/repo-scope-index");
    }
    let clone = run_git_clone(
        &host,
        &upstream.path().display().to_string(),
        None,
        None,
        &dest,
        None,
    );
    let rev_parse = run_git_rev_parse(&host, &dest, None);
    unsafe {
        std::env::remove_var(git_dir);
        std::env::remove_var(git_index_file);
    }
    clone.expect("clone must ignore inherited GIT_DIR/GIT_INDEX_FILE");
    let head = rev_parse.expect("rev-parse must ignore inherited GIT_DIR/GIT_INDEX_FILE");
    assert_eq!(head.len(), 40, "expected a full commit hash, got: {head}");
}

#[test]
fn captures_git_clone_stdout_and_stderr_to_log_dir() {
    if !git_available() {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let upstream = tempdir().expect("upstream");
    run_git_init(upstream.path());
    git_commit_in(upstream.path(), "README.md", "hello\n", "init");
    let root_dir = tempdir().expect("root");
    let log_root = tempdir().expect("log root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.code_sources.push(CodeSourceConfig {
        source_type: "git".to_owned(),
        repo: Some(upstream.path().display().to_string()),
        branch: None,
        credential_ref: None,
        name: Some("upstream".to_owned()),
    });
    let secrets = empty_secret_store();
    let home = runtime_home();
    let log_paths = WorkspaceLogPaths::for_run(log_root.path(), "irun_test_run_001");
    let report = materialize_workspace(&workspace, &secrets, home.path(), Some(&log_paths))
        .expect("clone with log capture");

    let report_log_dir = report
        .log_dir
        .as_ref()
        .expect("log_dir should be Some when log_paths supplied");
    assert_eq!(report_log_dir, &log_paths.run_dir);
    assert!(report_log_dir.is_dir(), "run-level log dir must exist");

    let source_log_dir = report.code[0]
        .log_dir
        .as_ref()
        .expect("per-source log_dir set");
    assert!(source_log_dir.starts_with(&log_paths.run_dir));
    // Capture filenames carry a per-attempt nanosecond suffix, so match on prefix.
    let captures = capture_names(source_log_dir);
    assert!(
        has_capture(&captures, CAPTURE_TAG_GIT_CLONE, ".stdout"),
        "no git-clone.*.stdout capture under {}: {captures:?}",
        source_log_dir.display(),
    );
    assert!(
        has_capture(&captures, CAPTURE_TAG_GIT_CLONE, ".stderr"),
        "no git-clone.*.stderr capture under {}: {captures:?}",
        source_log_dir.display(),
    );
    let rev_parse_stdout = captures
        .iter()
        .find(|n| n.starts_with(&format!("{CAPTURE_TAG_GIT_REV_PARSE}.")) && n.ends_with(".stdout"))
        .expect("git-rev-parse.*.stdout capture missing");
    let head = std::fs::read_to_string(source_log_dir.join(rev_parse_stdout))
        .expect("read rev-parse stdout");
    assert!(
        head.trim().chars().all(|c| c.is_ascii_hexdigit()),
        "expected hex commit hash in capture, got `{head}`",
    );
}

#[cfg(unix)]
#[test]
fn capture_files_are_created_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().expect("tempdir");
    let written = write_command_capture(Some(dir.path()), CAPTURE_TAG_GIT_CLONE, b"out", b"err")
        .expect("capture");
    assert!(written.is_some());
    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        !entries.is_empty(),
        "capture must produce at least one file"
    );
    for entry in entries {
        let metadata = entry.metadata().expect("stat");
        let mode = metadata.permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o600,
            "capture file {:?} should be owner-only (0o600), got {:o}",
            entry.path(),
            mode,
        );
    }
}

#[test]
fn capture_filenames_do_not_overwrite_across_repeated_calls() {
    let dir = tempdir().expect("tempdir");
    let _ = write_command_capture(
        Some(dir.path()),
        CAPTURE_TAG_GIT_CLONE,
        b"first stdout",
        b"first stderr",
    )
    .expect("first write");
    // Spin briefly so the nanosecond stamp differs on coarse clocks.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let _ = write_command_capture(
        Some(dir.path()),
        CAPTURE_TAG_GIT_CLONE,
        b"second stdout",
        b"second stderr",
    )
    .expect("second write");
    let stdouts: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&format!("{CAPTURE_TAG_GIT_CLONE}.")) && n.ends_with(".stdout"))
        .collect();
    assert_eq!(
        stdouts.len(),
        2,
        "expected 2 distinct stdout captures, got {stdouts:?}",
    );
}

#[test]
fn rejects_existing_non_empty_destination_without_sentinel() {
    if !git_available() {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let upstream = tempdir().expect("upstream");
    run_git_init(upstream.path());
    git_commit_in(upstream.path(), "README.md", "x", "init");
    let root_dir = tempdir().expect("root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.code_sources.push(CodeSourceConfig {
        source_type: "git".to_owned(),
        repo: Some(upstream.path().display().to_string()),
        branch: None,
        credential_ref: None,
        name: Some("upstream".to_owned()),
    });
    let dest = root_dir.path().join(CODE_LANE_DIR).join("upstream");
    std::fs::create_dir_all(&dest).expect("create");
    std::fs::write(dest.join("stowed.bin"), b"existing").expect("write");
    let secrets = empty_secret_store();
    let home = runtime_home();
    let err =
        materialize_workspace(&workspace, &secrets, home.path(), None).expect_err("non-empty");
    assert!(matches!(
        err,
        StackError::WorkspaceDestinationNotEmpty { .. }
    ));
    assert_eq!(
        std::fs::read(dest.join("stowed.bin")).expect("kept"),
        b"existing"
    );
}

#[test]
fn copies_local_data_source_and_skips_on_rerun() {
    let upstream = tempdir().expect("upstream");
    let nested = upstream.path().join("inner");
    std::fs::create_dir(&nested).expect("inner");
    std::fs::write(upstream.path().join("a.txt"), b"alpha").expect("a");
    std::fs::set_permissions(
        upstream.path().join("a.txt"),
        std::fs::Permissions::from_mode(0o600),
    )
    .expect("chmod a");
    std::fs::write(nested.join("b.txt"), b"beta").expect("b");
    let root_dir = tempdir().expect("root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.data_sources.push(local_source(upstream.path()));
    let secrets = empty_secret_store();
    let home = runtime_home();
    let report = materialize_workspace(&workspace, &secrets, home.path(), None).expect("ok");
    assert_eq!(report.data[0].outcome, MaterializeOutcome::Created);
    let dest = root_dir.path().join(DATA_LANE_DIR).join("dataset");
    assert_eq!(std::fs::read(dest.join("a.txt")).expect("a"), b"alpha");
    assert_eq!(mode_of(&dest.join("a.txt")), 0o600);
    assert_eq!(
        std::fs::read(dest.join("inner").join("b.txt")).expect("b"),
        b"beta"
    );
    assert!(dest.join(SOURCE_SENTINEL_FILE).is_file());
    let umask_probe = root_dir.path().join("umask-probe");
    std::fs::create_dir(&umask_probe).expect("umask probe");
    assert_eq!(mode_of(&dest.join("inner")), mode_of(&umask_probe));
    assert!(staging_leftovers(home.path()).is_empty());
    let rerun = materialize_workspace(&workspace, &secrets, home.path(), None).expect("rerun");
    assert_eq!(rerun.data[0].outcome, MaterializeOutcome::Verified);
}

#[test]
fn local_source_replaces_a_lone_stale_sentinel() {
    let upstream = tempdir().expect("upstream");
    std::fs::write(upstream.path().join("a.txt"), b"alpha").expect("a");
    let root_dir = tempdir().expect("root");
    let dest = root_dir.path().join(DATA_LANE_DIR).join("dataset");
    std::fs::create_dir_all(&dest).expect("dest");
    std::fs::write(
        dest.join(SOURCE_SENTINEL_FILE),
        r#"{"schema":1,"type":"local","path":"/elsewhere","bytes":0,"entries":0}"#,
    )
    .expect("stale sentinel");
    let mut workspace = workspace_with(root_dir.path());
    workspace.data_sources.push(local_source(upstream.path()));
    let home = runtime_home();

    let report = materialize_workspace(&workspace, &empty_secret_store(), home.path(), None)
        .expect("stale sentinel replaced");

    assert_eq!(report.data[0].outcome, MaterializeOutcome::Created);
    assert_eq!(std::fs::read(dest.join("a.txt")).expect("a"), b"alpha");
    let sentinel = std::fs::read_to_string(dest.join(SOURCE_SENTINEL_FILE)).expect("sentinel");
    assert!(!sentinel.contains("/elsewhere"), "sentinel: {sentinel}");
}

#[test]
fn destination_or_lane_root_linked_inside_the_root_is_followed() {
    let upstream = tempdir().expect("upstream");
    std::fs::write(upstream.path().join("a.txt"), b"alpha").expect("a");
    let home = runtime_home();
    for planted in [
        Path::new(DATA_LANE_DIR).join("dataset"),
        PathBuf::from(DATA_LANE_DIR),
    ] {
        let workspace_root = tempdir().expect("root");
        let real = workspace_root.path().join("real");
        std::fs::create_dir(&real).expect("real");
        let link = workspace_root.path().join(&planted);
        std::fs::create_dir_all(link.parent().expect("parent")).expect("link parent");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let mut workspace = workspace_with(workspace_root.path());
        workspace.data_sources.push(local_source(upstream.path()));

        materialize_workspace(&workspace, &empty_secret_store(), home.path(), None)
            .expect("contained link");

        let landed = workspace_root
            .path()
            .join(DATA_LANE_DIR)
            .join("dataset/a.txt");
        assert_eq!(std::fs::read(&landed).expect("landed"), b"alpha");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("link kept")
                .file_type()
                .is_symlink()
        );
    }
    assert!(staging_leftovers(home.path()).is_empty());
}

#[test]
fn destination_or_lane_root_linked_outside_the_root_is_refused_and_left_untouched() {
    let upstream = tempdir().expect("upstream");
    std::fs::write(upstream.path().join("a.txt"), b"alpha").expect("a");
    let outside = tempdir().expect("outside");
    let home = runtime_home();
    for planted in [
        Path::new(DATA_LANE_DIR).join("dataset"),
        PathBuf::from(DATA_LANE_DIR),
    ] {
        let workspace_root = tempdir().expect("root");
        let link = workspace_root.path().join(&planted);
        std::fs::create_dir_all(link.parent().expect("parent")).expect("link parent");
        std::os::unix::fs::symlink(outside.path(), &link).expect("symlink");
        let mut workspace = workspace_with(workspace_root.path());
        workspace.data_sources.push(local_source(upstream.path()));

        let err = materialize_workspace(&workspace, &empty_secret_store(), home.path(), None)
            .expect_err("symlinked destination");

        assert!(
            matches!(err, StackError::WorkspaceDestinationOutsideRoot { .. }),
            "{}: {err:?}",
            planted.display()
        );
        assert_eq!(
            std::fs::read_dir(outside.path()).expect("outside").count(),
            0,
            "nothing may land outside the workspace"
        );
    }
    assert!(staging_leftovers(home.path()).is_empty());
}

#[test]
fn captures_local_data_copy_to_log_dir() {
    let upstream = tempdir().expect("upstream");
    std::fs::write(upstream.path().join("dataset.txt"), b"alpha").expect("write");
    let root_dir = tempdir().expect("root");
    let log_root = tempdir().expect("log root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.data_sources.push(local_source(upstream.path()));
    let secrets = empty_secret_store();
    let home = runtime_home();
    let log_paths = WorkspaceLogPaths::for_run(log_root.path(), "irun_data_local");
    let report = materialize_workspace(&workspace, &secrets, home.path(), Some(&log_paths))
        .expect("materialize");
    let source_log_dir = report.data[0].log_dir.as_ref().expect("data log dir");
    assert!(source_log_dir.starts_with(&log_paths.run_dir));
    let captures = capture_names(source_log_dir);
    assert!(has_capture(&captures, CAPTURE_TAG_COPY, ".stdout"));
    assert!(has_capture(&captures, CAPTURE_TAG_COPY, ".stderr"));
    let copy_stdout = captures
        .iter()
        .find(|name| name.starts_with(&format!("{CAPTURE_TAG_COPY}.")) && name.ends_with(".stdout"))
        .expect("copy stdout capture");
    let copy_stdout_text =
        std::fs::read_to_string(source_log_dir.join(copy_stdout)).expect("copy stdout text");
    assert!(copy_stdout_text.contains("bytes=5"));
    assert!(copy_stdout_text.contains("entries=1"));
}

#[test]
fn captures_https_download_failure_to_log_dir() {
    let root_dir = tempdir().expect("root");
    let log_root = tempdir().expect("log root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.data_sources.push(DataSourceConfig {
        source_type: "https".to_owned(),
        name: Some("dataset".to_owned()),
        path: None,
        url: Some("https://127.0.0.1:1/dataset.tar.gz".to_owned()),
        expected_sha256: None,
        max_download_bytes: None,
        max_extracted_bytes: None,
        bucket: None,
        prefix: None,
        region: None,
        access_key_ref: None,
        secret_key_ref: None,
    });
    let secrets = empty_secret_store();
    let home = runtime_home();
    let log_paths = WorkspaceLogPaths::for_run(log_root.path(), "irun_data_https_fail");
    let err = materialize_workspace(&workspace, &secrets, home.path(), Some(&log_paths))
        .expect_err("download should fail");
    assert!(
        matches!(err, StackError::SafeDownloadFailed { .. }),
        "got: {err:?}",
    );
    let data_log_dir = log_paths.run_dir.join("data-000");
    let captures = capture_names(&data_log_dir);
    assert!(has_capture(&captures, CAPTURE_TAG_DOWNLOAD, ".stderr"));
    assert!(!root_dir.path().join(DATA_LANE_DIR).join("dataset").exists());
}

#[test]
fn capture_failure_after_local_copy_leaves_no_destination_or_staging() {
    let upstream = tempdir().expect("upstream");
    std::fs::write(upstream.path().join("dataset.txt"), b"alpha").expect("write");
    let root_dir = tempdir().expect("root");
    let home = runtime_home();
    let context = context(home.path(), root_dir.path());
    context
        .destination
        .ensure_lane_root(Path::new(DATA_LANE_DIR))
        .expect("lane root");
    let relative = Path::new(DATA_LANE_DIR).join("dataset");
    let log_file = tempfile::NamedTempFile::new().expect("log file");

    let err = materialize_local(
        0,
        &local_source(upstream.path()),
        "dataset",
        &relative,
        &context,
        Some(log_file.path()),
    )
    .expect_err("capture write should fail");
    assert!(
        matches!(err, StackError::WorkspaceMaterializeFailed { .. }),
        "got: {err:?}",
    );
    assert!(
        !root_dir.path().join(&relative).exists(),
        "a failed source must not leave a partial destination",
    );
    assert!(staging_leftovers(home.path()).is_empty());
}

#[test]
fn failed_error_capture_does_not_mask_download_error() {
    let root_dir = tempdir().expect("root");
    let home = runtime_home();
    let context = context(home.path(), root_dir.path());
    let relative = Path::new(DATA_LANE_DIR).join("dataset");
    let log_file = tempfile::NamedTempFile::new().expect("log file");
    let source = DataSourceConfig {
        source_type: "https".to_owned(),
        name: Some("dataset".to_owned()),
        path: None,
        url: Some("https://127.0.0.1:1/dataset.tar.gz".to_owned()),
        expected_sha256: None,
        max_download_bytes: None,
        max_extracted_bytes: None,
        bucket: None,
        prefix: None,
        region: None,
        access_key_ref: None,
        secret_key_ref: None,
    };

    let err = materialize_https(
        0,
        &source,
        "dataset",
        &relative,
        &context,
        Some(log_file.path()),
    )
    .expect_err("download should fail");
    assert!(
        matches!(err, StackError::SafeDownloadFailed { .. }),
        "got: {err:?}",
    );
}

#[test]
fn git_clone_against_nonexistent_path_surfaces_typed_command_failure() {
    if !git_available() {
        eprintln!("skip git_clone_against_nonexistent_path: git not in PATH");
        return;
    }
    let root_dir = tempdir().expect("root");
    let bogus = root_dir.path().join("does-not-exist");
    let mut workspace = workspace_with(root_dir.path());
    workspace.code_sources.push(CodeSourceConfig {
        source_type: "git".to_owned(),
        repo: Some(bogus.display().to_string()),
        branch: None,
        credential_ref: None,
        name: Some("bogus".to_owned()),
    });
    let secrets = empty_secret_store();
    let home = runtime_home();
    let err = materialize_workspace(&workspace, &secrets, home.path(), None)
        .expect_err("git clone of missing local repo must fail");
    match err {
        StackError::WorkspaceCommandFailed {
            command,
            stderr_tail,
            exit,
        } => {
            assert_eq!(command, "git clone");
            assert!(!stderr_tail.is_empty(), "stderr_tail must not be empty");
            assert!(exit.is_some(), "git clone must report an exit code");
        }
        other => panic!("expected WorkspaceCommandFailed, got {other:?}"),
    }
    assert!(!root_dir.path().join(CODE_LANE_DIR).join("bogus").exists());
    assert!(staging_leftovers(home.path()).is_empty());
}

#[test]
fn local_source_with_hard_links_copies_without_a_workload_identity() {
    let upstream = tempdir().expect("upstream");
    std::fs::write(upstream.path().join("original.txt"), b"shared").expect("original");
    std::fs::hard_link(
        upstream.path().join("original.txt"),
        upstream.path().join("deduped.txt"),
    )
    .expect("hard link");
    let secrets = empty_secret_store();
    let home = runtime_home();

    for source in [
        upstream.path().to_path_buf(),
        upstream.path().join("deduped.txt"),
    ] {
        let root_dir = tempdir().expect("root");
        let mut workspace = workspace_with(root_dir.path());
        workspace.data_sources.push(local_source(&source));
        let report = materialize_workspace(&workspace, &secrets, home.path(), None)
            .expect("hard-linked source copies");
        assert_eq!(report.data[0].outcome, MaterializeOutcome::Created);
        let dest = root_dir.path().join(DATA_LANE_DIR).join("dataset");
        assert_eq!(
            std::fs::read(dest.join("deduped.txt")).expect("deduped"),
            b"shared"
        );
    }
}

#[test]
fn rejects_local_source_containing_symlink() {
    let upstream = tempdir().expect("upstream");
    std::fs::write(upstream.path().join("real.txt"), b"x").expect("real");
    std::os::unix::fs::symlink("real.txt", upstream.path().join("link.txt")).expect("symlink");
    let root_dir = tempdir().expect("root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.data_sources.push(local_source(upstream.path()));
    let secrets = empty_secret_store();
    let home = runtime_home();
    let err = materialize_workspace(&workspace, &secrets, home.path(), None).expect_err("symlink");
    assert!(
        matches!(
            err,
            StackError::WorkspaceMaterializeFailed { ref reason } if reason.contains("symlink")
        ),
        "got: {err:?}"
    );
    assert!(!root_dir.path().join(DATA_LANE_DIR).join("dataset").exists());
    assert!(staging_leftovers(home.path()).is_empty());
}

#[test]
#[cfg(feature = "test-fixtures")]
fn s3_source_materializes_against_mock_endpoint() {
    // The mock ignores the Authorization header, like a localhost MinIO with
    // signing disabled.
    use axum::Router;
    use axum::extract::{Path as AxumPath, Query};
    use axum::http::header;
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;

    struct MockState {
        objects: Vec<(String, Vec<u8>)>,
    }
    let state = Arc::new(Mutex::new(MockState {
        objects: vec![
            ("data/one.txt".to_owned(), b"alpha".to_vec()),
            ("data/sub/two.bin".to_owned(), b"beta-body".to_vec()),
        ],
    }));

    let list_state = Arc::clone(&state);
    let get_state = Arc::clone(&state);
    let app = Router::new()
        .route(
            "/{bucket}",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let state = Arc::clone(&list_state);
                async move {
                    let prefix = query.get("prefix").cloned().unwrap_or_default();
                    let body = {
                        let state = state.lock().expect("state");
                        let mut xml = String::from(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult>",
                        );
                        for (key, bytes) in &state.objects {
                            if !key.starts_with(&prefix) {
                                continue;
                            }
                            xml.push_str(&format!(
                                "<Contents><Key>{}</Key><Size>{}</Size><ETag>\"x\"</ETag></Contents>",
                                key,
                                bytes.len()
                            ));
                        }
                        xml.push_str("<IsTruncated>false</IsTruncated></ListBucketResult>");
                        xml
                    };
                    Response::builder()
                        .header(header::CONTENT_TYPE, "application/xml")
                        .body(axum::body::Body::from(body))
                        .unwrap()
                }
            }),
        )
        .route(
            "/{bucket}/{*key}",
            get(move |AxumPath((_bucket, key)): AxumPath<(String, String)>| {
                let state = Arc::clone(&get_state);
                async move {
                    let state = state.lock().expect("state");
                    for (object_key, bytes) in &state.objects {
                        if object_key == &key {
                            return Response::builder()
                                .header(header::CONTENT_TYPE, "application/octet-stream")
                                .body(axum::body::Body::from(bytes.clone()))
                                .unwrap();
                        }
                    }
                    (axum::http::StatusCode::NOT_FOUND, "missing").into_response()
                }
            }),
        );

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            tx.send(addr).expect("send addr");
            axum::serve(listener, app).await.expect("serve");
        });
    });
    let addr = rx.recv().expect("mock addr");

    let home = tempdir().expect("home");
    let mut secrets = SecretStore::open_or_create(home.path()).expect("store");
    secrets
        .set_many([
            ("AWS_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE"),
            (
                "AWS_SECRET_ACCESS_KEY",
                "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            ),
        ])
        .expect("set secrets");

    let root_dir = tempdir().expect("root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.data_sources.push(DataSourceConfig {
        source_type: "s3".to_owned(),
        name: Some("research".to_owned()),
        path: None,
        url: None,
        expected_sha256: None,
        max_download_bytes: None,
        max_extracted_bytes: None,
        bucket: Some("example".to_owned()),
        prefix: Some("data/".to_owned()),
        region: Some("us-east-1".to_owned()),
        access_key_ref: Some("AWS_ACCESS_KEY_ID".to_owned()),
        secret_key_ref: Some("AWS_SECRET_ACCESS_KEY".to_owned()),
    });

    let log_root = tempdir().expect("log root");
    let log_paths = WorkspaceLogPaths::for_run(log_root.path(), "irun_s3_mock");

    // SAFETY: tests in this binary share env; the mock URL is per-test and is
    // unset on the way out.
    unsafe {
        std::env::set_var("ACP_STACK_S3_ENDPOINT_OVERRIDE", format!("http://{addr}"));
    }
    let result = materialize_workspace(&workspace, &secrets, home.path(), Some(&log_paths));
    unsafe {
        std::env::remove_var("ACP_STACK_S3_ENDPOINT_OVERRIDE");
    }

    let report = result.expect("s3 materialize");
    let dest = root_dir.path().join(DATA_LANE_DIR).join("research");
    assert_eq!(report.data[0].outcome, MaterializeOutcome::Created);
    assert_eq!(
        std::fs::read(dest.join("one.txt")).expect("one.txt"),
        b"alpha"
    );
    assert_eq!(
        std::fs::read(dest.join("sub/two.bin")).expect("two.bin"),
        b"beta-body"
    );
    assert!(dest.join(SOURCE_SENTINEL_FILE).is_file());
    let source_log_dir = report.data[0].log_dir.as_ref().expect("s3 log dir");
    assert!(source_log_dir.starts_with(&log_paths.run_dir));
    let captures = capture_names(source_log_dir);
    assert!(has_capture(&captures, CAPTURE_TAG_S3_DOWNLOAD, ".stdout"));
    assert!(has_capture(&captures, CAPTURE_TAG_S3_DOWNLOAD, ".stderr"));

    unsafe {
        std::env::set_var("ACP_STACK_S3_ENDPOINT_OVERRIDE", format!("http://{addr}"));
    }
    let rerun = materialize_workspace(&workspace, &secrets, home.path(), None);
    unsafe {
        std::env::remove_var("ACP_STACK_S3_ENDPOINT_OVERRIDE");
    }
    assert_eq!(
        rerun.expect("rerun").data[0].outcome,
        MaterializeOutcome::Verified
    );

    drop(handle);
}

#[test]
fn s3_source_fails_when_secret_refs_missing() {
    // Locks in the gating order sentinel-check → destination prepare →
    // resolve creds, so a missing secret means no network IO.
    let root_dir = tempdir().expect("root");
    let mut workspace = workspace_with(root_dir.path());
    workspace.data_sources.push(DataSourceConfig {
        source_type: "s3".to_owned(),
        name: Some("dataset".to_owned()),
        path: None,
        url: None,
        expected_sha256: None,
        max_download_bytes: None,
        max_extracted_bytes: None,
        bucket: Some("example".to_owned()),
        prefix: Some("data/".to_owned()),
        region: Some("us-east-1".to_owned()),
        access_key_ref: Some("AWS_ACCESS_KEY_ID".to_owned()),
        secret_key_ref: Some("AWS_SECRET_ACCESS_KEY".to_owned()),
    });
    let secrets = empty_secret_store();
    let home = runtime_home();
    let err = materialize_workspace(&workspace, &secrets, home.path(), None)
        .expect_err("missing secrets");
    assert!(
        matches!(err, StackError::SecretNotFound { .. }),
        "got: {err:?}"
    );
}

#[test]
fn askpass_helper_is_executable() {
    let path = write_askpass_helper().expect("ok");
    let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let _ = std::fs::remove_file(&path);
}
