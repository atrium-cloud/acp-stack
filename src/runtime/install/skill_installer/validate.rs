//! Name validation for skill installs: the gate between untrusted source and
//! archive names and any path joined onto a real directory.

use super::*;

pub(super) fn validate_skill_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        });
    if valid {
        Ok(())
    } else {
        Err(StackError::SkillInstallInvalidName {
            name: name.to_owned(),
        })
    }
}

// Existing installs may have nested or frontmatter-derived names from the
// removed curated catalog, so management accepts a superset of new skill names.
pub(crate) fn validate_install_target_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.split('/').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':'))
                && segment
                    .bytes()
                    .next()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric())
                && segment
                    .bytes()
                    .next_back()
                    .is_some_and(|byte| byte.is_ascii_alphanumeric())
        });
    if valid {
        return Ok(());
    }
    Err(StackError::SkillInstallFailed {
        reason: format!("skill install name `{name}` is not a safe relative path"),
    })
}

pub(super) fn validate_github_owner(owner: &str) -> Result<()> {
    if crate::config::is_valid_github_owner(owner) {
        Ok(())
    } else {
        Err(StackError::SkillInstallInvalidSource {
            source_id: format!("{SOURCE_CUSTOM_GITHUB_PREFIX}{owner}"),
        })
    }
}
