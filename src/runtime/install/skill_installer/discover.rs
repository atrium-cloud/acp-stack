//! Skill discovery over an extracted archive or an existing install root.

use super::*;

/// Download a source and list its installable skills. Blocking (network + extract), so call it
/// off the async runtime.
pub fn inspect_source(source: &ResolvedSkillSource) -> Result<Vec<SkillMetadata>> {
    let (_tempdir, archive_root) = fetch_and_extract_source(source)?;
    discover_source_skills(&archive_root)
}

/// Enumerate installable skills from an already-extracted archive.
pub fn discover_source_skills(archive_root: &Path) -> Result<Vec<SkillMetadata>> {
    let mut skills = Vec::new();
    let base = archive_root.join(CUSTOM_SKILLS_DIRECTORY);
    let entries = match std::fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(skills),
        Err(source) => {
            return Err(skill_io_err("read source directory", &base, source));
        }
    };
    for entry in entries {
        let entry =
            entry.map_err(|source| skill_io_err("read source directory entry", &base, source))?;
        let leaf = entry.file_name().to_string_lossy().into_owned();
        if validate_skill_name(&leaf).is_err() {
            continue;
        }
        let descriptor = entry.path().join(SKILL_DESCRIPTOR);
        let Ok(metadata) = std::fs::symlink_metadata(&descriptor) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        // `add` accepts any regular descriptor, so a malformed `SKILL.md` degrades to the
        // leaf name here instead of failing the listing.
        let descriptor = read_skill_descriptor(&descriptor).ok();
        skills.push(SkillMetadata {
            selector: leaf.clone(),
            name: descriptor
                .as_ref()
                .map(|descriptor| descriptor.name.clone())
                .unwrap_or_else(|| leaf.clone()),
            description: descriptor.and_then(|descriptor| descriptor.description),
            path: format!("{CUSTOM_SKILLS_DIRECTORY}/{leaf}"),
        });
    }
    skills.sort_by(|left, right| left.selector.cmp(&right.selector));
    Ok(skills)
}

/// How a skill-tree walk treats entries it did not expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CollectPolicy {
    /// The walk feeds a copy, so an unexpected entry (symlink, special file) is an error.
    Port,
    /// Nothing is copied, so unexpected entries are skipped with a warning.
    Link,
}

fn collect_skill_directories(
    workload: &WorkloadHome,
    policy: CollectPolicy,
    root: &Path,
    directory: &Path,
    candidates: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let strict = policy == CollectPolicy::Port;
    let at_root = directory == root;
    let descriptor = directory.join(SKILL_DESCRIPTOR);
    match workload.stat(&descriptor) {
        Ok(Some(metadata)) => {
            if metadata.kind != EntryKind::File {
                if strict {
                    return Err(StackError::SkillInstallFailed {
                        reason: format!(
                            "skill descriptor `{}` must be a regular SKILL.md file",
                            descriptor.display()
                        ),
                    });
                }
                tracing::warn!(
                    path = %descriptor.display(),
                    "skipping skill: descriptor is not a regular SKILL.md file"
                );
                return Ok(());
            }
            let relative = directory
                .strip_prefix(root)
                .map_err(|source| skill_io_err("resolve source skill path", directory, source))?;
            let skill_name = relative
                .components()
                .map(|component| match component {
                    Component::Normal(value) => value.to_str().map(str::to_owned),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .map(|components| components.join("/"))
                .filter(|name| !name.is_empty())
                .ok_or_else(|| StackError::SkillInstallFailed {
                    reason: format!(
                        "skill descriptor `{}` does not map to a portable skill directory",
                        descriptor.display()
                    ),
                })?;
            if let Err(error) = validate_install_target_name(&skill_name) {
                if strict {
                    return Err(error);
                }
                tracing::warn!(
                    path = %directory.display(),
                    error = %error,
                    "skipping skill: directory does not map to a valid link name"
                );
                return Ok(());
            }
            if strict {
                validate_skill_dir_for_port(workload, directory)?;
            }
            candidates.push((skill_name, directory.to_path_buf()));
            return Ok(());
        }
        Ok(None) => {}
        Err(source) => {
            if strict || at_root {
                return Err(skill_io_err("stat skill descriptor", &descriptor, source));
            }
            tracing::warn!(
                path = %descriptor.display(),
                error = %source,
                "skipping skill: could not stat descriptor"
            );
            return Ok(());
        }
    }

    let entries = match workload.list_dir(directory) {
        Ok(entries) => entries,
        Err(source) => {
            if strict || at_root {
                return Err(skill_io_err(
                    "read source skills directory",
                    directory,
                    source,
                ));
            }
            tracing::warn!(
                path = %directory.display(),
                error = %source,
                "skipping unreadable skills directory"
            );
            return Ok(());
        }
    };
    for (name, metadata) in entries {
        let entry_path = directory.join(name);
        if metadata.kind == EntryKind::Symlink {
            if strict {
                return Err(StackError::SkillInstallFailed {
                    reason: format!("refusing to port symlink `{}`", entry_path.display()),
                });
            }
            tracing::warn!(
                path = %entry_path.display(),
                "skipping symlinked entry in skills directory"
            );
            continue;
        }
        if metadata.kind == EntryKind::Dir {
            collect_skill_directories(workload, policy, root, &entry_path, candidates)?;
        } else if metadata.kind != EntryKind::File {
            if strict {
                return Err(StackError::SkillInstallFailed {
                    reason: format!("refusing to port special file `{}`", entry_path.display()),
                });
            }
            tracing::warn!(
                path = %entry_path.display(),
                "skipping special file in skills directory"
            );
        }
    }
    Ok(())
}

pub(super) fn collect_port_skill_directories(
    workload: &WorkloadHome,
    source_root: &Path,
    directory: &Path,
    candidates: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    collect_skill_directories(
        workload,
        CollectPolicy::Port,
        source_root,
        directory,
        candidates,
    )
}

pub(super) fn collect_link_skill_directories(
    workload: &WorkloadHome,
    install_root: &Path,
    directory: &Path,
    candidates: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    collect_skill_directories(
        workload,
        CollectPolicy::Link,
        install_root,
        directory,
        candidates,
    )
}

pub(super) fn find_skill_dir(
    source: &ResolvedSkillSource,
    archive_root: &Path,
    selector: &str,
) -> Result<(String, PathBuf)> {
    validate_skill_name(selector)?;
    let candidate = archive_root.join(CUSTOM_SKILLS_DIRECTORY).join(selector);
    if candidate.exists() {
        validate_skill_candidate(&candidate, selector)?;
        return Ok((selector.to_owned(), candidate));
    }
    Err(StackError::SkillInstallSkillMissing {
        source_id: source.id.clone(),
        skill: selector.to_owned(),
    })
}

fn validate_skill_candidate(candidate: &Path, selector: &str) -> Result<()> {
    let metadata = std::fs::symlink_metadata(candidate)
        .map_err(|source| skill_io_err("stat skill directory", candidate, source))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(StackError::SkillInstallFailed {
            reason: format!("skill `{selector}` source path is not a regular directory"),
        });
    }
    let descriptor = candidate.join(SKILL_DESCRIPTOR);
    let descriptor_metadata = std::fs::symlink_metadata(&descriptor)
        .map_err(|source| skill_io_err("stat skill descriptor", &descriptor, source))?;
    if descriptor_metadata.file_type().is_symlink() || !descriptor_metadata.is_file() {
        return Err(StackError::SkillInstallFailed {
            reason: format!("skill `{selector}` descriptor must be a regular SKILL.md file"),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SkillDescriptor {
    name: String,
    description: Option<String>,
}

fn read_skill_descriptor(descriptor: &Path) -> Result<SkillDescriptor> {
    #[derive(Deserialize)]
    struct Frontmatter {
        name: String,
        #[serde(default)]
        description: Option<String>,
    }

    let body = std::fs::read_to_string(descriptor)
        .map_err(|source| skill_io_err("read skill descriptor", descriptor, source))?;
    let mut lines = body.lines();
    if lines.next() != Some("---") {
        return Err(StackError::SkillInstallFailed {
            reason: format!(
                "skill descriptor `{}` is missing YAML frontmatter",
                descriptor.display()
            ),
        });
    }
    let mut yaml = String::new();
    let mut closed = false;
    for line in lines {
        if line == "---" {
            closed = true;
            break;
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    if !closed {
        return Err(StackError::SkillInstallFailed {
            reason: format!(
                "skill descriptor `{}` has unterminated YAML frontmatter",
                descriptor.display()
            ),
        });
    }
    let frontmatter: Frontmatter = serde_norway::from_str(&yaml)
        .map_err(|source| skill_io_err("parse skill descriptor frontmatter", descriptor, source))?;
    Ok(SkillDescriptor {
        name: frontmatter.name,
        description: frontmatter
            .description
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
    })
}
