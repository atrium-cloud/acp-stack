use super::super::*;
use super::support::*;

#[test]
fn resolve_source_ref_resolves_configured_user_source() {
    let sources = vec![user_source("my-org", "my-org/my-skills", "dev")];

    let resolved = resolve_source_ref("my-org", &sources).expect("resolve");

    assert_eq!(resolved.id, "my-org");
    assert_eq!(resolved.owner, "my-org");
    assert_eq!(resolved.repo, "my-skills");
    assert_eq!(resolved.branch, "dev");
    assert_eq!(resolved.url, "https://github.com/my-org/my-skills");
}

#[test]
fn resolve_source_ref_resolves_ad_hoc_github_references() {
    let repo = resolve_source_ref("github:acme/widgets", &[]).expect("ad-hoc repo");
    assert_eq!(repo.id, "acme-widgets-skills");
    assert_eq!(
        (repo.owner.as_str(), repo.repo.as_str()),
        ("acme", "widgets")
    );
    assert_eq!(repo.branch, DEFAULT_SKILL_SOURCE_BRANCH);

    let owner = resolve_source_ref("github:acme", &[]).expect("owner-only");
    assert_eq!(owner.id, "acme-skills");
    assert_eq!(owner.repo, CUSTOM_SKILLS_REPO);
    assert_eq!(owner.url, "https://github.com/acme/skills");
    assert_eq!(owner.branch, DEFAULT_SKILL_SOURCE_BRANCH);
}

#[test]
fn resolve_source_ref_rejects_unknown_and_invalid_sources() {
    for reference in [
        "nonsense",
        "github:acme/..",
        "github:acme/.",
        "github:acme/repo/extra",
    ] {
        let err = resolve_source_ref(reference, &[]).expect_err("invalid source");
        assert!(matches!(err, StackError::SkillInstallInvalidSource { .. }));
    }
}
