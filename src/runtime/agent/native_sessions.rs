//! Agent-native session files: where each harness keeps its session store, how a store names the
//! directory for a cwd, and the header that ties a file to its agent session id.

use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::agent_env_declares;
use crate::error::{Result, StackError};
use crate::runtime::agent::config_io::WorkloadHome;
use crate::workload_fs::{self, EntryKind};

// === CONSTANTS ===

/// Bound for one session file read from or written to an agent's store.
pub const NATIVE_SESSION_FILE_LIMIT: u64 = 32 * 1024 * 1024;
const PI_SESSION_STORE: &str = ".pi/agent/sessions";
const PI_SETTINGS_FILE: &str = ".pi/agent/settings.json";
const PI_SESSION_DIR_SETTING: &str = "sessionDir";
/// Env vars that move Pi's session store away from [`PI_SESSION_STORE`].
const PI_SESSION_STORE_ENV: [&str; 2] = ["PI_CODING_AGENT_SESSION_DIR", "PI_CODING_AGENT_DIR"];
const SESSION_FILE_EXTENSION: &str = ".jsonl";
const SESSION_HEADER_TYPE: &str = "session";

/// An agent-native session file, as exported and as imported.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeSessionFile {
    pub filename: String,
    pub content: String,
}

/// A session file accepted for import, with its store location relative to the workload home.
#[derive(Debug)]
pub struct ValidatedSessionFile {
    pub agent_session_id: String,
    /// The header cwd relative to the workspace root; empty for the root itself.
    pub cwd_relative: PathBuf,
    pub store_path: PathBuf,
}

#[derive(Deserialize)]
struct SessionHeader {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    cwd: String,
}

pub fn has_session_store(harness: &str, env: &[String], workload: &WorkloadHome) -> bool {
    session_store(harness, env, workload).is_ok()
}

/// The store `harness` reads below the workload home, or unsupported when env or settings move it.
pub fn session_store(harness: &str, env: &[String], workload: &WorkloadHome) -> Result<PathBuf> {
    let unsupported = || native_session_error("agent.native_sessions_unsupported");
    let declared = |name| agent_env_declares(env, name);
    if harness != "pi" || PI_SESSION_STORE_ENV.into_iter().any(declared) {
        return Err(unsupported());
    }
    // Pi ignores a settings file it cannot parse.
    let session_dir = workload
        .read(&workload.home().join(PI_SETTINGS_FILE))?
        .and_then(|content| serde_json::from_slice::<serde_json::Value>(&content).ok())
        .and_then(|value| value[PI_SESSION_DIR_SETTING].as_str().map(str::to_owned));
    if session_dir.is_some_and(|dir| !dir.is_empty()) {
        return Err(unsupported());
    }
    Ok(PathBuf::from(PI_SESSION_STORE))
}

/// Pi's directory for a cwd: the path without its leading `/`, every separator and `:` as `-`,
/// wrapped in `--`.
fn cwd_directory(cwd: &Path) -> String {
    let spelled = cwd.to_string_lossy();
    let trimmed = spelled.strip_prefix('/').unwrap_or(&spelled);
    format!("--{}--", trimmed.replace(['/', '\\', ':'], "-"))
}

/// Validate an import's filename and first-line header against `workspace_root`.
pub fn validate_session_file(
    store: &Path,
    file: &NativeSessionFile,
    workspace_root: &Path,
) -> Result<ValidatedSessionFile> {
    if file.content.len() as u64 > NATIVE_SESSION_FILE_LIMIT {
        return Err(native_session_error("session.native_file_too_large"));
    }
    let invalid = || native_session_error("session.native_file_invalid");
    let filename_id = Some(file.filename.as_str())
        .filter(|name| !name.contains(['/', '\\', '\0']))
        .and_then(|name| name.strip_suffix(SESSION_FILE_EXTENSION))
        .and_then(|stem| stem.rsplit_once('_'))
        .filter(|(prefix, id)| !prefix.is_empty() && !id.is_empty())
        .ok_or_else(invalid)?
        .1;
    let first_line = file.content.lines().next().ok_or_else(invalid)?;
    let header: SessionHeader = serde_json::from_str(first_line).map_err(|_| invalid())?;
    let cwd = Path::new(&header.cwd);
    let escapes = !cwd.is_absolute() || cwd.components().any(|part| part == Component::ParentDir);
    if header.kind != SESSION_HEADER_TYPE || header.id != filename_id || escapes {
        return Err(invalid());
    }
    let normalized: PathBuf = cwd.components().collect();
    let cwd_relative = normalized
        .strip_prefix(workspace_root)
        .map_err(|_| invalid())?;
    Ok(ValidatedSessionFile {
        cwd_relative: cwd_relative.to_path_buf(),
        store_path: store.join(cwd_directory(&normalized)).join(&file.filename),
        agent_session_id: header.id,
    })
}

/// The store file of `agent_session_id`, relative to the workload home, from any cwd directory.
pub fn find_session_file(
    workload: &WorkloadHome,
    store: &Path,
    agent_session_id: &str,
) -> Result<Option<PathBuf>> {
    let store = store.to_path_buf();
    let suffix = format!("_{agent_session_id}{SESSION_FILE_EXTENSION}");
    workload.run(move |anchor, _| {
        let directories = match workload_fs::list_dir(anchor, &store) {
            Err(StackError::WorkloadFsNotFound { .. }) => return Ok(None),
            listed => listed?,
        };
        for (directory, info) in directories {
            if info.kind != EntryKind::Dir {
                continue;
            }
            let directory = store.join(directory);
            for (name, info) in workload_fs::list_dir(anchor, &directory)? {
                if info.kind == EntryKind::File && name.as_bytes().ends_with(suffix.as_bytes()) {
                    return Ok(Some(directory.join(name)));
                }
            }
        }
        Ok(None)
    })
}

/// The store file of `agent_session_id`; `session.native_file_not_found` when the agent wrote none.
pub fn read_session_file(
    workload: &WorkloadHome,
    store: &Path,
    agent_session_id: &str,
) -> Result<NativeSessionFile> {
    let not_found = || native_session_error("session.native_file_not_found");
    let path = find_session_file(workload, store, agent_session_id)?.ok_or_else(not_found)?;
    let read_path = path.clone();
    let content = workload
        .run(move |anchor, _| workload_fs::read_file(anchor, &read_path, NATIVE_SESSION_FILE_LIMIT))
        .map_err(|error| match error {
            StackError::WorkspaceTooLarge { .. } => {
                native_session_error("session.native_file_too_large")
            }
            StackError::WorkloadFsNotFound { .. } => not_found(),
            other => other,
        })?;
    let content = String::from_utf8(content).map_err(|source| StackError::ConfigRead {
        path: workload.home().join(&path),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
    })?;
    let filename = path.file_name().unwrap_or_default().to_string_lossy();
    Ok(NativeSessionFile {
        filename: filename.into_owned(),
        content,
    })
}

/// Create the file at its store path; an existing file there answers `session.native_file_exists`.
pub fn write_session_file(
    workload: &WorkloadHome,
    file: &ValidatedSessionFile,
    content: Vec<u8>,
) -> Result<()> {
    let path = file.store_path.clone();
    workload
        .run(move |anchor, options| workload_fs::write_file_new(anchor, &path, &content, options))
        .map_err(|error| match error {
            StackError::WorkloadFsAlreadyExists { .. } => {
                native_session_error("session.native_file_exists")
            }
            other => other,
        })
}

/// Remove a file [`write_session_file`] wrote; one already gone is not an error.
pub fn remove_session_file(workload: &WorkloadHome, file: &ValidatedSessionFile) -> Result<()> {
    let path = file.store_path.clone();
    workload.run(
        move |anchor, _| match workload_fs::remove_file(anchor, &path) {
            Err(StackError::WorkloadFsNotFound { .. }) => Ok(()),
            removed => removed,
        },
    )
}

pub fn native_session_error(code: &'static str) -> StackError {
    StackError::NativeSessionFile { code }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/workspace";
    const ID: &str = "0b3c7a52-6f4e-4d1a-9a57-2f0f8c1d9e44";

    fn session_file(filename_id: &str, cwd: &str) -> NativeSessionFile {
        NativeSessionFile {
            filename: format!("2026-11-30T09-00-00-000Z_{filename_id}.jsonl"),
            content: format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"{ID}\",\"timestamp\":\"2026-11-30T09:00:00.000Z\",\"cwd\":\"{cwd}\"}}\n{{\"type\":\"message\"}}\n"
            ),
        }
    }

    fn validate(file: &NativeSessionFile) -> Result<ValidatedSessionFile> {
        validate_session_file(Path::new(PI_SESSION_STORE), file, Path::new(ROOT))
    }

    fn assert_code<T: std::fmt::Debug>(result: Result<T>, code: &str) {
        match result {
            Err(StackError::NativeSessionFile { code: actual }) => assert_eq!(actual, code),
            other => panic!("expected {code}, got {other:?}"),
        }
    }

    #[test]
    fn a_pi_session_file_lands_in_the_store_directory_of_its_cwd() {
        let file = session_file(ID, "/workspace/app/");
        let validated = validate(&file).expect("valid file");
        assert_eq!(validated.agent_session_id, ID);
        assert_eq!(validated.cwd_relative, PathBuf::from("app"));
        let directory = Path::new(PI_SESSION_STORE).join("--workspace-app--");
        assert_eq!(validated.store_path, directory.join(&file.filename));
        let root = validate(&session_file(ID, ROOT)).expect("root cwd");
        assert_eq!(root.cwd_relative, PathBuf::new());
        assert!(
            root.store_path
                .starts_with(".pi/agent/sessions/--workspace--")
        );
    }

    #[test]
    fn imports_refuse_mismatched_or_escaping_files() {
        let invalid = "session.native_file_invalid";
        assert_code(validate(&session_file("9d1e2c3b", ROOT)), invalid);
        for cwd in ["/workspace/../etc", "/srv/other", "workspace"] {
            assert_code(validate(&session_file(ID, cwd)), invalid);
        }
        let mut file = session_file(ID, ROOT);
        file.filename = format!("../{}", file.filename);
        assert_code(validate(&file), invalid);
        file.filename = format!("{ID}.jsonl");
        assert_code(validate(&file), invalid);
        file.content = "{\"type\":\"message\"}\n".to_owned();
        assert_code(validate(&file), invalid);
    }

    #[test]
    fn a_moved_or_unknown_store_is_unsupported() {
        let home = tempfile::tempdir().expect("home");
        let workload = WorkloadHome::with_process_credentials(home.path(), home.path());
        let unsupported = |harness: &str, env: &[String]| {
            let store = session_store(harness, env, &workload);
            assert_code(store, "agent.native_sessions_unsupported");
        };
        let store = session_store("pi", &[], &workload).expect("default store");
        assert_eq!(store, PathBuf::from(PI_SESSION_STORE));
        unsupported("codex", &[]);
        unsupported("pi", &["PI_CODING_AGENT_SESSION_DIR".to_owned()]);
        unsupported("pi", &["PI_CODING_AGENT_DIR=/srv/pi".to_owned()]);
        let settings = home.path().join(PI_SETTINGS_FILE);
        std::fs::create_dir_all(settings.parent().expect("agent dir")).expect("agent dir");
        std::fs::write(&settings, r#"{"sessionDir":"/srv/sessions"}"#).expect("settings");
        unsupported("pi", &[]);
    }

    #[test]
    fn a_written_file_is_found_and_read_back_from_its_cwd_directory() {
        let home = tempfile::tempdir().expect("home");
        let workload = WorkloadHome::with_process_credentials(home.path(), home.path());
        let store = Path::new(PI_SESSION_STORE);
        assert_code(
            read_session_file(&workload, store, ID),
            "session.native_file_not_found",
        );
        let file = session_file(ID, "/workspace/app");
        let validated = validate(&file).expect("valid file");
        let content = file.content.clone().into_bytes();
        write_session_file(&workload, &validated, content.clone()).expect("write");
        assert_eq!(read_session_file(&workload, store, ID).expect("read"), file);
        let again = write_session_file(&workload, &validated, content);
        assert_code(again, "session.native_file_exists");
        remove_session_file(&workload, &validated).expect("remove");
        assert_eq!(find_session_file(&workload, store, ID).expect("find"), None);
    }
}
