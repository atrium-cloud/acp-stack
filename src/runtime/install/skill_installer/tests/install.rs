use super::super::*;
use super::support::*;

#[test]
fn rejects_invalid_skill_names() {
    for name in [
        "",
        "Upper",
        "two--dash",
        "-bad",
        "bad_",
        "bad//name",
        "nested/skill",
    ] {
        let err = parse_skill_names(&[name.to_owned()]).expect_err("invalid");
        assert!(matches!(err, StackError::SkillInstallInvalidName { .. }));
    }
}

#[test]
fn rejects_duplicate_skill_names() {
    let err = parse_skill_names(&["repo-map,repo-map".to_owned()]).expect_err("duplicate rejected");
    assert!(matches!(err, StackError::SkillInstallFailed { .. }));
}

#[test]
fn install_from_extracted_root_copies_multiple_skills() {
    let archive = tempfile::tempdir().expect("archive");
    let home = tempfile::tempdir().expect("home");
    write_skill(archive.path(), "skills", "repo-map");
    write_skill(archive.path(), "skills", "code-review");
    let destination = canonical_temp_home(&home).join(".agents/skills");
    let catalog = RegistryCatalog::load_embedded().expect("registry");

    let report = install_from_extracted_root(
        &source(),
        archive.path(),
        &home_workload(&home),
        &destination,
        &["repo-map,code-review".to_owned()],
    )
    .expect("install");
    let listed =
        list_installed_skills(&home_workload(&home), opencode_entry(&catalog)).expect("list");

    assert_eq!(report.installed.len(), 2);
    assert!(
        destination
            .join("repo-map")
            .join(SKILL_DESCRIPTOR)
            .is_file()
    );
    assert!(destination.join("code-review").join("script.sh").is_file());
    assert_eq!(
        std::fs::read_to_string(destination.join("repo-map").join(MANAGED_SKILL_MARKER))
            .expect("marker"),
        "openai-skills\nopenai/skills\n"
    );
    let provenance = listed
        .iter()
        .map(|skill| (skill.source.as_deref(), skill.repo.as_deref()))
        .collect::<Vec<_>>();
    assert_eq!(
        provenance,
        [(Some("openai-skills"), Some("openai/skills")); 2]
    );
}

#[test]
fn install_from_extracted_root_does_not_extract_plugin_skills() {
    let archive = tempfile::tempdir().expect("archive");
    let home = tempfile::tempdir().expect("home");
    write_skill(archive.path(), "plugins/example/skills", "nested-skill");

    let err = install_from_extracted_root(
        &source(),
        archive.path(),
        &home_workload(&home),
        &canonical_temp_home(&home).join(".agents/skills"),
        &["nested-skill".to_owned()],
    )
    .expect_err("plugin skill is outside the direct skills directory");

    assert!(matches!(err, StackError::SkillInstallSkillMissing { .. }));
}

#[test]
fn install_from_extracted_root_rejects_missing_skill() {
    let archive = tempfile::tempdir().expect("archive");
    let home = tempfile::tempdir().expect("home");

    let err = install_from_extracted_root(
        &source(),
        archive.path(),
        &home_workload(&home),
        &canonical_temp_home(&home).join(".agents/skills"),
        &["missing-skill".to_owned()],
    )
    .expect_err("missing skill");

    assert!(matches!(err, StackError::SkillInstallSkillMissing { .. }));
}

#[test]
fn install_from_extracted_root_rejects_descriptor_symlink() {
    let archive = tempfile::tempdir().expect("archive");
    let home = tempfile::tempdir().expect("home");
    let skill_dir = archive.path().join("skills/linked-skill");
    std::fs::create_dir_all(&skill_dir).expect("skill dir");
    std::fs::write(archive.path().join("target.md"), "# Skill\n").expect("target");
    #[cfg(unix)]
    std::os::unix::fs::symlink("../../target.md", skill_dir.join(SKILL_DESCRIPTOR))
        .expect("symlink");

    #[cfg(unix)]
    {
        let err = install_from_extracted_root(
            &source(),
            archive.path(),
            &home_workload(&home),
            &canonical_temp_home(&home).join(".agents/skills"),
            &["linked-skill".to_owned()],
        )
        .expect_err("symlink descriptor rejected");
        assert!(matches!(err, StackError::SkillInstallFailed { .. }));
    }
}

#[test]
fn install_from_extracted_root_rejects_target_conflict() {
    let archive = tempfile::tempdir().expect("archive");
    let home = tempfile::tempdir().expect("home");
    write_skill(archive.path(), "skills", "repo-map");
    let destination = canonical_temp_home(&home).join(".agents/skills");
    std::fs::create_dir_all(destination.join("repo-map")).expect("target");

    let err = install_from_extracted_root(
        &source(),
        archive.path(),
        &home_workload(&home),
        &destination,
        &["repo-map".to_owned()],
    )
    .expect_err("target conflict");

    assert!(matches!(err, StackError::SkillInstallTargetConflict { .. }));
}

#[test]
fn install_from_extracted_root_skips_existing_skill() {
    let archive = tempfile::tempdir().expect("archive");
    let home = tempfile::tempdir().expect("home");
    write_skill(archive.path(), "skills", "repo-map");
    let destination = canonical_temp_home(&home).join(".agents/skills");
    std::fs::create_dir_all(destination.join("repo-map")).expect("target");
    std::fs::write(
        destination.join("repo-map").join(SKILL_DESCRIPTOR),
        "# Old\n",
    )
    .expect("descriptor");

    let report = install_from_extracted_root(
        &source(),
        archive.path(),
        &home_workload(&home),
        &destination,
        &["repo-map".to_owned()],
    )
    .expect("idempotent skip");

    assert!(report.installed.is_empty());
    assert_eq!(report.skipped.len(), 1);
}

#[test]
#[cfg(unix)]
fn all_skills_installed_rejects_symlinked_target() {
    let home = tempfile::tempdir().expect("home");
    let destination = canonical_temp_home(&home).join(".agents/skills");
    let external = tempfile::tempdir().expect("external");
    std::fs::create_dir_all(&destination).expect("destination");
    std::fs::write(external.path().join(SKILL_DESCRIPTOR), "# Skill\n").expect("descriptor");
    std::os::unix::fs::symlink(external.path(), destination.join("repo-map")).expect("symlink");

    assert!(!all_skills_installed(
        &home_workload(&home),
        &destination,
        &["repo-map".to_owned()]
    ));
}

#[test]
#[cfg(unix)]
fn install_from_extracted_root_follows_a_symlinked_destination_ancestor() {
    let archive = tempfile::tempdir().expect("archive");
    let home = tempfile::tempdir().expect("home");
    let dotfiles = tempfile::tempdir().expect("dotfiles");
    write_skill(archive.path(), "skills", "repo-map");
    let home_path = canonical_temp_home(&home);
    std::os::unix::fs::symlink(dotfiles.path(), home_path.join(".agents")).expect("symlink");
    let destination = home_path.join(".agents/skills");

    install_from_extracted_root(
        &source(),
        archive.path(),
        &home_workload(&home),
        &destination,
        &["repo-map".to_owned()],
    )
    .expect("install through the symlinked ancestor");

    assert!(dotfiles.path().join("skills/repo-map/SKILL.md").is_file());
    assert!(all_skills_installed(
        &home_workload(&home),
        &destination,
        &["repo-map".to_owned()]
    ));
    assert!(
        std::fs::symlink_metadata(home_path.join(".agents"))
            .expect("link kept")
            .file_type()
            .is_symlink()
    );
}

#[test]
fn expands_home_relative_install_dir() {
    let home = Path::new("/tmp/test-home");
    assert_eq!(
        expand_agent_skills_install_dir(home, "~/.agents/skills").expect("expand"),
        Path::new("/tmp/test-home/.agents/skills")
    );
}
