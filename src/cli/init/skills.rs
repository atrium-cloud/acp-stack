use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::{Result, StackError};
use crate::runtime::agent::config_io::WorkloadHome;
use crate::runtime::install::agent_registry::RegistryCatalog;
use crate::runtime::install::skill_installer::{
    ResolvedSkillSource, SOURCE_CUSTOM_GITHUB_PREFIX, SkillInstallReport, SkillLinkOutcome,
    all_skills_installed, expand_agent_skills_install_dir, install_from_github,
    link_agent_skills_best_effort, parse_skill_names, resolve_source_ref,
};
use crate::state::InitStepRecord;

use super::{InitArgs, prompt, prompts_enabled};

#[derive(Debug, Clone)]
pub(super) struct InitSkillInstallPlan {
    pub(super) workload: WorkloadHome,
    pub(super) destination_root: PathBuf,
    pub(super) selections: Vec<InitSkillSelectionPlan>,
}

#[derive(Debug, Clone)]
pub(super) struct InitSkillSelectionPlan {
    pub(super) source: ResolvedSkillSource,
    pub(super) skills: Vec<String>,
}

/// Only a freshly created starter config reaches this prompt, so there are no
/// configured sources to offer: the source is always an ad-hoc GitHub reference.
pub(super) fn prompt_init_skills_if_needed(
    args: &mut InitArgs,
    config: &Config,
    registry: &RegistryCatalog,
) -> Result<()> {
    if args.resume || args.no_skills || args.skills_source.is_some() || !args.skills.is_empty() {
        return Ok(());
    }
    let interactive = prompts_enabled(args);
    if !interactive || !args.prompt_skills || agent_install_dir(config, registry).is_none() {
        return Ok(());
    }

    let reference = prompt::text(
        prompt::HostedPromptKind::SkillsGithubOwner,
        interactive,
        "GitHub owner or owner/repo (blank to skip)",
        false,
    )?
    .unwrap_or_default();
    let reference = reference.trim();
    if reference.is_empty() {
        args.no_skills = true;
        return Ok(());
    }
    args.skills_source = Some(format!("{SOURCE_CUSTOM_GITHUB_PREFIX}{reference}"));
    prompt_manual_skill_names(interactive, args)
}

fn prompt_manual_skill_names(interactive: bool, args: &mut InitArgs) -> Result<()> {
    let skills = prompt::text(
        prompt::HostedPromptKind::SkillsManualNames,
        interactive,
        "skills (comma-separated dash-case, blank to skip)",
        false,
    )?
    .unwrap_or_default();
    let skills = skills.trim();
    if skills.is_empty() {
        args.no_skills = true;
        args.skills_source = None;
        return Ok(());
    }
    args.skills = vec![skills.to_owned()];
    Ok(())
}

pub(super) fn resolve_skill_install_plan(
    args: &InitArgs,
    home: &Path,
    config: &Config,
    registry: &RegistryCatalog,
) -> Result<Option<InitSkillInstallPlan>> {
    if args.no_skills || (args.skills_source.is_none() && args.skills.is_empty()) {
        return Ok(None);
    }

    let install_dir =
        agent_install_dir(config, registry).ok_or_else(|| StackError::SkillInstallFailed {
            reason: format!(
                "agent `{}` does not declare an Agent Skills install directory",
                config.agent.id
            ),
        })?;
    let workload = WorkloadHome::resolve(config, home)?;
    let destination_root = expand_agent_skills_install_dir(workload.home(), install_dir)?;
    let source_argument = args
        .skills_source
        .as_deref()
        .ok_or(StackError::MissingField {
            field: "--skills-source",
        })?;
    if args.skills.is_empty() {
        return Err(StackError::MissingField { field: "--skills" });
    }
    let source = resolve_source_ref(source_argument, &config.skills.sources)?;
    let skills = parse_skill_names(&args.skills)?;
    Ok(Some(InitSkillInstallPlan {
        workload,
        destination_root,
        selections: vec![InitSkillSelectionPlan { source, skills }],
    }))
}

pub(super) fn skill_install_postcondition_holds(
    plan: &InitSkillInstallPlan,
    _prior_steps: &[InitStepRecord],
) -> bool {
    plan.selections.iter().all(|selection| {
        all_skills_installed(&plan.workload, &plan.destination_root, &selection.skills)
    })
}

pub(super) fn install_init_skills(
    plan: &InitSkillInstallPlan,
    config: &Config,
    registry: &RegistryCatalog,
) -> Result<(Vec<SkillInstallReport>, SkillLinkOutcome)> {
    let reports = plan
        .selections
        .iter()
        .map(|selection| {
            install_from_github(
                &selection.source,
                &plan.workload,
                &plan.destination_root,
                &selection.skills,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let link_outcome = registry
        .lookup(&config.agent.id)
        .map(|entry| link_agent_skills_best_effort(&plan.workload, entry))
        .unwrap_or(SkillLinkOutcome {
            report: None,
            error: None,
        });
    Ok((reports, link_outcome))
}

fn agent_install_dir<'a>(config: &Config, registry: &'a RegistryCatalog) -> Option<&'a str> {
    let entry = registry.lookup(&config.agent.id)?;
    if !entry.supports_agent_skills {
        return None;
    }
    entry.agent_skills_install_dir.as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved_source(id: &str) -> ResolvedSkillSource {
        ResolvedSkillSource {
            id: id.to_owned(),
            owner: "example".to_owned(),
            repo: "skills".to_owned(),
            url: "https://github.com/example/skills".to_owned(),
            branch: "main".to_owned(),
        }
    }

    fn install_skill_dir(root: &Path, name: &str) {
        let skill_dir = root.join(name);
        std::fs::create_dir_all(&skill_dir).expect("skill dir");
        std::fs::write(skill_dir.join("SKILL.md"), "# Skill\n").expect("descriptor");
    }

    #[test]
    fn postcondition_checks_direct_install_names() {
        let home = tempfile::tempdir().expect("home");
        let destination = home.path().canonicalize().expect("home").join("skills");
        install_skill_dir(&destination, "android");
        let plan = InitSkillInstallPlan {
            workload: WorkloadHome::with_process_credentials(home.path(), home.path()),
            destination_root: destination,
            selections: vec![InitSkillSelectionPlan {
                source: resolved_source("example"),
                skills: vec!["android".to_owned()],
            }],
        };

        assert!(skill_install_postcondition_holds(&plan, &[]));
    }

    #[test]
    fn install_plan_resolves_configured_source() {
        let home = tempfile::tempdir().expect("home");
        let mut config = crate::config::load_config_from_str(include_str!(
            "../../../tests/fixtures/valid-opencode-stack.toml"
        ))
        .expect("config");
        config.skills.sources.push(crate::config::UserSkillSource {
            alias: "my-org".to_owned(),
            github: "my-org/custom-skills".to_owned(),
            branch: "dev".to_owned(),
            trusted: true,
        });
        let registry = RegistryCatalog::load_embedded().expect("registry");
        let args = InitArgs {
            no_skills: false,
            skills_source: Some("my-org".to_owned()),
            skills: vec!["repo-map".to_owned()],
            ..InitArgs::default()
        };

        let plan = resolve_skill_install_plan(&args, home.path(), &config, &registry)
            .expect("install plan")
            .expect("requested plan");

        assert_eq!(plan.selections.len(), 1);
        assert_eq!(plan.selections[0].source.id, "my-org");
        assert_eq!(plan.selections[0].source.repo, "custom-skills");
        assert_eq!(plan.selections[0].source.branch, "dev");
        assert_eq!(plan.selections[0].skills, ["repo-map"]);
    }
}
