//! Skill source resolution for configured `[[skills.sources]]` entries and
//! ad-hoc `github:<owner>[/<repo>]` references.

use super::*;

pub fn resolve_source_ref(
    source_ref: &str,
    user_sources: &[UserSkillSource],
) -> Result<ResolvedSkillSource> {
    let trimmed = source_ref.trim();
    if let Some(user) = user_sources.iter().find(|source| source.alias == trimmed) {
        return resolved_user_source(user);
    }
    if let Some(rest) = trimmed.strip_prefix(SOURCE_CUSTOM_GITHUB_PREFIX) {
        return resolve_ad_hoc_github(rest);
    }
    Err(StackError::SkillInstallInvalidSource {
        source_id: trimmed.to_owned(),
    })
}

fn resolved_user_source(user: &UserSkillSource) -> Result<ResolvedSkillSource> {
    let (owner, repo) = split_owner_repo(&user.github)?;
    Ok(github_repo_source(
        user.alias.clone(),
        owner,
        repo,
        user.branch.clone(),
    ))
}

fn resolve_ad_hoc_github(rest: &str) -> Result<ResolvedSkillSource> {
    if rest.contains('/') {
        let (owner, repo) = split_owner_repo(rest)?;
        Ok(github_repo_source(
            format!("{owner}-{repo}-skills"),
            owner,
            repo,
            DEFAULT_SKILL_SOURCE_BRANCH.to_owned(),
        ))
    } else {
        validate_github_owner(rest)?;
        Ok(github_repo_source(
            format!("{rest}-skills"),
            rest.to_owned(),
            CUSTOM_SKILLS_REPO.to_owned(),
            DEFAULT_SKILL_SOURCE_BRANCH.to_owned(),
        ))
    }
}

fn github_repo_source(
    id: String,
    owner: String,
    repo: String,
    branch: String,
) -> ResolvedSkillSource {
    ResolvedSkillSource {
        id,
        url: format!("https://github.com/{owner}/{repo}"),
        owner,
        repo,
        branch,
    }
}

pub(super) fn split_owner_repo(github: &str) -> Result<(String, String)> {
    let mut parts = github.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(repo), None) => {
            validate_github_owner(owner)?;
            validate_github_repo(repo)?;
            Ok((owner.to_owned(), repo.to_owned()))
        }
        _ => Err(StackError::SkillInstallInvalidSource {
            source_id: github.to_owned(),
        }),
    }
}

fn validate_github_repo(repo: &str) -> Result<()> {
    if crate::config::is_valid_github_repo(repo) {
        Ok(())
    } else {
        Err(StackError::SkillInstallInvalidSource {
            source_id: repo.to_owned(),
        })
    }
}
