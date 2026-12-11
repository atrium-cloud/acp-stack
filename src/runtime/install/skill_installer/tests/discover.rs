use super::super::*;
use super::support::*;

#[test]
fn discover_source_skills_reads_frontmatter() {
    let archive = tempfile::tempdir().expect("archive");
    write_skill_with_frontmatter(archive.path(), "skills/repo-map", "repo-map");
    write_skill_with_frontmatter(archive.path(), "skills/code-review", "code-review");

    let skills = discover_source_skills(archive.path()).expect("discover");

    let selectors = skills
        .iter()
        .map(|skill| skill.selector.as_str())
        .collect::<Vec<_>>();
    assert_eq!(selectors, ["code-review", "repo-map"]);
    assert_eq!(skills[1].name, "repo-map");
    assert_eq!(skills[1].description.as_deref(), Some("test"));
    assert_eq!(skills[1].path, "skills/repo-map");
}

#[test]
fn discover_source_skills_degrades_on_malformed_descriptor() {
    // `add` installs a skill whose SKILL.md is any regular file, so `source get` must surface
    // malformed-frontmatter siblings degraded to the leaf name rather than omitting them.
    let archive = tempfile::tempdir().expect("archive");
    write_skill_with_frontmatter(archive.path(), "skills/good", "good");
    write_skill(archive.path(), "skills", "broken");

    let skills = discover_source_skills(archive.path()).expect("discover");

    let selectors = skills
        .iter()
        .map(|skill| skill.selector.as_str())
        .collect::<Vec<_>>();
    assert_eq!(selectors, ["broken", "good"]);
    let broken = &skills[0];
    assert_eq!(broken.name, "broken");
    assert!(broken.description.is_none());
}
