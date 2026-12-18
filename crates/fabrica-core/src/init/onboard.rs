//! Pure repository setup decisions and reviewable changes to the init scaffold.

use super::{StarterFile, starter_repository_files};
use crate::completion::evaluate_human_merge_gate;
use crate::config::{CliOverrides, ConfigTrustSource, EnvOverrides, FabricaConfig, MergeStrategy};
use crate::governance::{
    CODEOWNERS_BLOCK_END, CODEOWNERS_BLOCK_START, CODEOWNERS_CANONICAL_PATH, CodeownersFile,
    RepositoryRule, RulesetAudit, RulesetOptions, RulesetPayload, audit_effective_rules,
    build_default_branch_ruleset, render_managed_codeowners_block, sync_managed_codeowners_block,
    verify_codeowners_parity,
};
use serde_yaml_ng::Value;
use std::collections::BTreeMap;

pub const CONFIG: &str = ".fabrica/config.yml";
const GUIDE: &str = "AGENTS.md";
const CI_NOTE: &str = "# Fabrica required CI contexts: ";
const GUIDANCE: &str = "## Fabrica\n\nRun the local check configured in `.fabrica/config.yml` before committing.\nLeave changes to `merge.require_human_paths` for human review.\n";
const MANUAL: &str =
    "cannot safely edit this YAML layout; fill in missing settings in .fabrica/config.yml manually";

pub type SetupFiles = BTreeMap<String, String>;

pub fn setup_paths() -> Vec<&'static str> {
    starter_repository_files(None)
        .into_iter()
        .map(|file| file.relative_path)
        .chain([GUIDE, CODEOWNERS_CANONICAL_PATH])
        .collect()
}

pub fn parse_config(yaml: &str, repo: &str) -> Result<FabricaConfig, &'static str> {
    let config = FabricaConfig::load_from_yaml_str_with_trust_source(
        Some(yaml),
        ConfigTrustSource::UntrustedLocalFallback,
        &EnvOverrides::default(),
        &CliOverrides::default(),
    )
    .map_err(
        |_| "invalid .fabrica/config.yml; check the version, approvals, merge strategy and paths",
    )?;
    if config
        .repo
        .as_ref()
        .is_some_and(|name| !name.eq_ignore_ascii_case(repo))
    {
        return Err("ambiguous target: .fabrica/config.yml repo differs from origin");
    }
    config
        .check_runner_min_version(
            &semver::Version::parse(env!("CARGO_PKG_VERSION")).expect("package version"),
        )
        .map_err(|_| "upgrade fabrica to satisfy runner.min_version")?;
    Ok(config)
}

#[derive(Default)]
pub struct SetupDecisions {
    pub check: Option<String>,
    pub contexts: Option<Vec<String>>,
    pub approvals: Option<u8>,
    pub strategy: Option<MergeStrategy>,
    pub paths: Option<Vec<String>>,
    active_contexts: bool,
}

impl SetupDecisions {
    pub fn discover(
        repo: &str,
        yaml: Option<&str>,
        rules: &[RepositoryRule],
    ) -> Result<Self, &'static str> {
        let mut choices = Self::default();
        if let Some(yaml) = yaml {
            let config = parse_config(yaml, repo)?;
            // Resolved defaults are not decisions made by the repository.
            let raw: Value = serde_yaml_ng::from_str(yaml).map_err(|_| MANUAL)?;
            if !raw["checks"]["local_command"].is_null() {
                choices.check = config.checks.local_command;
            }
            if !raw["review"]["required_approvals"].is_null() {
                choices.approvals = Some(config.review.required_approvals);
            }
            if !raw["merge"]["strategy"].is_null() {
                choices.strategy = Some(config.merge.strategy);
            }
            if !raw["merge"]["require_human_paths"].is_null() {
                choices.paths = Some(config.merge.require_human_paths);
            }
            choices.contexts = required_contexts(yaml)?;
        }
        let mut contexts = Vec::new();
        let mut approvals = 0;
        let mut allowed = vec![
            MergeStrategy::Squash,
            MergeStrategy::Merge,
            MergeStrategy::Rebase,
        ];
        for rule in rules {
            match rule {
                RepositoryRule::RequiredStatusChecks { parameters } => {
                    for check in &parameters.required_status_checks {
                        if !contexts.contains(&check.context) {
                            contexts.push(check.context.clone());
                        }
                    }
                }
                RepositoryRule::PullRequest { parameters } => {
                    approvals = approvals.max(parameters.required_approving_review_count);
                    if let Some(methods) = &parameters.allowed_merge_methods {
                        allowed.retain(|m| methods.contains(m));
                    }
                }
                RepositoryRule::RequiredLinearHistory => {
                    allowed.retain(|m| *m != MergeStrategy::Merge);
                }

                _ => {}
            }
        }
        if !contexts.is_empty() && choices.contexts.is_none() {
            choices.active_contexts = true;
            choices.contexts = Some(contexts);
        }
        if (1..=2).contains(&approvals) {
            choices.approvals.get_or_insert(approvals);
        }
        if let [method] = allowed.as_slice() {
            choices.strategy.get_or_insert(*method);
        }
        Ok(choices)
    }

    pub fn prepare(
        &self,
        repo: &str,
        existing: &SetupFiles,
    ) -> Result<(SetupFiles, FabricaConfig), &'static str> {
        let mut files = existing.clone();
        for StarterFile {
            relative_path,
            content,
        } in starter_repository_files(Some(repo))
        {
            files.entry(relative_path.into()).or_insert(content);
        }
        let yaml = files.get_mut(CONFIG).expect("starter config");
        let mut paths = self.paths.clone().ok_or("choose reserved paths")?;
        if paths.iter().any(|p| p.trim().is_empty()) {
            return Err("reserved paths cannot be blank");
        }
        if !evaluate_human_merge_gate(&[CODEOWNERS_CANONICAL_PATH.into()], &paths, &[], &[])
            .requires_human_merge
        {
            paths.push(CODEOWNERS_CANONICAL_PATH.into());
        }
        let check = self
            .check
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .ok_or("choose a local check command")?;
        let approvals = self.approvals.ok_or("choose one or two approvals")?;
        let method = self.strategy.ok_or("choose a merge method")?;
        let contexts = self.contexts.as_ref().ok_or("choose CI contexts")?;
        let mut expected: Value = serde_yaml_ng::from_str(yaml).map_err(|_| MANUAL)?;
        for (section, key, value) in [
            ("checks", "local_command", serde_json::json!(check)),
            ("review", "required_approvals", serde_json::json!(approvals)),
            ("merge", "strategy", serde_json::json!(method)),
            ("merge", "require_human_paths", serde_json::json!(paths)),
        ] {
            let wanted = serde_yaml_ng::to_value(&value).map_err(|_| MANUAL)?;
            if expected[section][key] != wanted {
                set_field(yaml, section, key, &value.to_string())?;
                expected[section][key] = wanted;
            }
        }
        // CI names are operator inputs to the Ruleset recipe, not runner config keys.
        if !self.active_contexts && !yaml.lines().any(|line| line.starts_with(CI_NOTE)) {
            append(yaml, &format!("{CI_NOTE}{}\n", serde_json::json!(contexts)));
        }
        if serde_yaml_ng::from_str::<Value>(yaml).map_err(|_| MANUAL)? != expected {
            return Err(MANUAL);
        }
        let config = parse_config(yaml, repo)?;
        ruleset_plan(&config, contexts)?;
        let guide = files.entry(GUIDE.into()).or_insert_with(|| "---\ntitle: Agent Guide\ndescription: Repository checks and human review requirements\n---\n".into());
        if !guide.to_ascii_lowercase().contains("fabrica") {
            append(guide, &format!("\n{GUIDANCE}"));
        }
        Ok((files, config))
    }
}

pub(crate) fn required_contexts(yaml: &str) -> Result<Option<Vec<String>>, &'static str> {
    let mut notes = yaml.lines().filter_map(|line| line.strip_prefix(CI_NOTE));
    let Some(note) = notes.next() else {
        return Ok(None);
    };
    if notes.next().is_some() {
        return Err("duplicate required CI context notes in .fabrica/config.yml");
    }
    serde_json::from_str(note)
        .map(Some)
        .map_err(|_| "invalid required CI context note")
}

fn ruleset_plan(cfg: &FabricaConfig, contexts: &[String]) -> Result<RulesetPayload, &'static str> {
    build_default_branch_ruleset(
        cfg,
        &RulesetOptions {
            required_checks: contexts.to_vec(),
            ..RulesetOptions::default()
        },
    )
    .map_err(|_| "CI contexts cannot be blank")
}

pub struct MergedPolicy {
    pub config: FabricaConfig,
    contexts: Option<Vec<String>>,
}

pub fn merged_policy(
    repo: &str,
    files: &SetupFiles,
    tracked: &[String],
) -> Result<MergedPolicy, &'static str> {
    let yaml = files.get(CONFIG).ok_or("merge .fabrica/config.yml first")?;
    let cfg = parse_config(yaml, repo)?;
    let owners = files
        .get(CODEOWNERS_CANONICAL_PATH)
        .ok_or("merge scoped .github/CODEOWNERS first")?;
    let parsed = CodeownersFile::parse(owners);
    if !parsed.anomalies.is_empty()
        || verify_codeowners_parity(&parsed, &cfg.merge.require_human_paths, Some(tracked), &[])
            .has_errors()
    {
        return Err(
            "fix scoped .github/CODEOWNERS coverage on the default branch, including self-protection",
        );
    }
    Ok(MergedPolicy {
        config: cfg,
        contexts: required_contexts(yaml)?,
    })
}

/// Check the reviewed CI names in addition to doctor's effective-rule baseline.
pub fn audit_onboarding_rules(
    policy: &MergedPolicy,
    rules: &[RepositoryRule],
) -> Result<(RulesetAudit, Option<RulesetPayload>), &'static str> {
    if rules.is_empty() {
        let contexts = policy
            .contexts
            .as_deref()
            .ok_or("record required CI contexts in a reviewed setup PR before activating rules")?;
        return Ok((
            RulesetAudit::default(),
            Some(ruleset_plan(&policy.config, contexts)?),
        ));
    }
    let contexts = policy.contexts.as_deref().unwrap_or_default();
    let audit = audit_effective_rules(&policy.config, rules, Some(contexts));
    Ok((audit, None))
}

fn append(text: &mut String, addition: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(addition);
}

// Patch conventional block mappings only. The full YAML value comparison above
// rejects edits to the wrong key, including keys inside nested block scalars.
fn set_field(yaml: &mut String, section: &str, key: &str, value: &str) -> Result<(), &'static str> {
    let mut lines: Vec<_> = yaml.split_inclusive('\n').collect();
    let header = format!("{section}:");
    let field = format!("  {key}:");
    let Some(start) = lines.iter().position(|line| line.starts_with(&header)) else {
        append(yaml, &format!("{header}\n{field} {value}\n"));
        return Ok(());
    };
    let tail = lines[start][header.len()..].trim();
    if !tail.is_empty() && !tail.starts_with('#') {
        return Err(MANUAL);
    }
    let end = (start + 1..lines.len())
        .find(|&i| !lines[i].starts_with([' ', '#', '\r', '\n']))
        .unwrap_or(lines.len());
    let mut replacement = format!("{field} {value}");
    if let Some(i) = (start + 1..end).find(|&i| lines[i].starts_with(&field)) {
        if let Some((_, comment)) = lines[i].split_once(" #") {
            replacement.push_str(" #");
            replacement.push_str(comment.trim_end());
        }
        replacement.push('\n');
        let count = lines[i + 1..end]
            .iter()
            .take_while(|l| l.starts_with("    - "))
            .count();
        lines.splice(i..=i + count, [&replacement[..]]);
    } else {
        if !lines[start].ends_with('\n') {
            replacement.insert(0, '\n');
        }
        replacement.push('\n');
        lines.insert(start + 1, &replacement);
    }
    *yaml = lines.concat();
    Ok(())
}

pub fn managed_owners(files: &SetupFiles) -> Result<Vec<String>, &'static str> {
    let Some(text) = files.get(CODEOWNERS_CANONICAL_PATH) else {
        return Ok(vec![]);
    };
    if !text
        .lines()
        .any(|line| matches!(line.trim(), CODEOWNERS_BLOCK_START | CODEOWNERS_BLOCK_END))
    {
        return Ok(vec![]);
    }
    let block = text
        .split_once(CODEOWNERS_BLOCK_START)
        .and_then(|(_, tail)| tail.split_once(CODEOWNERS_BLOCK_END))
        .ok_or("repair CODEOWNERS managed block markers")?
        .0;
    let rules = CodeownersFile::parse(block).rules;
    let Some(first) = rules.first() else {
        return Ok(vec![]);
    };
    if rules.iter().any(|r| r.owners != first.owners) {
        return Err("reconcile mixed owners in the CODEOWNERS managed block manually");
    }
    Ok(first.owners.clone())
}

/// Return false only when a human must choose the owner for missing coverage.
pub fn prepare_owners(
    files: &mut SetupFiles,
    paths: &[String],
    owners: &[String],
) -> Result<bool, &'static str> {
    let text = files
        .get(CODEOWNERS_CANONICAL_PATH)
        .map_or("", String::as_str);
    let parsed = CodeownersFile::parse(text);
    let covered = |file: &CodeownersFile| {
        file.anomalies.is_empty() && !verify_codeowners_parity(file, paths, None, &[]).has_errors()
    };
    if !parsed.anomalies.is_empty() {
        return Err("resolve catch-all or invalid CODEOWNERS rules manually");
    }
    let managed = text
        .lines()
        .any(|line| matches!(line.trim(), CODEOWNERS_BLOCK_START | CODEOWNERS_BLOCK_END));
    if !managed && covered(&parsed) {
        return Ok(true);
    }
    if owners.is_empty() {
        return Ok(false);
    }
    let candidate = if managed {
        sync_managed_codeowners_block(text, paths, owners)
    } else {
        // Later custom rules retain precedence over generated defaults.
        render_managed_codeowners_block(paths, owners).map(|block| block + text)
    }
    .map_err(|_| "check human owners, managed markers and reserved path syntax")?;
    if !covered(&CodeownersFile::parse(&candidate)) {
        return Err("resolve CODEOWNERS overrides or unsupported patterns manually");
    }
    files.insert(CODEOWNERS_CANONICAL_PATH.into(), candidate);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_setup_adds_only_missing_decisions_and_keeps_existing_rules_and_forms() {
        let yaml = "# Keep me\nversion: 1\nchecks:\n  local_timeout_seconds: 123\nmerge:\n  strategy: merge\n  require_human_paths: [tools/check]\n";
        let form = ".github/ISSUE_TEMPLATE/work-item.yml";
        let existing = SetupFiles::from([
            (CONFIG.into(), yaml.into()),
            (form.into(), "custom form".into()),
            (GUIDE.into(), "# Team guidance\n".into()),
            (
                CODEOWNERS_CANONICAL_PATH.into(),
                "/tools/check @team/ops\n".into(),
            ),
        ]);
        let mut choices = SetupDecisions::discover("acme/demo", Some(yaml), &[]).unwrap();
        assert_eq!(choices.strategy, Some(MergeStrategy::Merge));
        assert!(choices.check.is_none() && choices.approvals.is_none());
        choices.check = Some("make test # verify".into());
        choices.approvals = Some(2);
        choices.contexts = Some(vec![]);
        let (mut files, cfg) = choices.prepare("acme/demo", &existing).unwrap();
        assert!(files[CONFIG].starts_with("# Keep me\nversion: 1\n"));
        assert_eq!(cfg.checks.local_timeout_seconds, 123);
        assert_eq!(
            cfg.checks.local_command.as_deref(),
            Some("make test # verify")
        );
        assert_eq!(files[form], "custom form");
        assert!(files[GUIDE].starts_with("# Team guidance\n"));
        let paths = &cfg.merge.require_human_paths;
        assert!(prepare_owners(&mut files, paths, &["@maintainer".into()]).unwrap());
        let parsed = CodeownersFile::parse(&files[CODEOWNERS_CANONICAL_PATH]);
        assert_eq!(parsed.evaluate_path("tools/check").owners, ["@team/ops"]);
        assert_eq!(
            parsed.evaluate_path(CODEOWNERS_CANONICAL_PATH).owners,
            ["@maintainer"]
        );
        let again = SetupDecisions::discover("acme/demo", Some(&files[CONFIG]), &[]).unwrap();
        assert_eq!(again.prepare("acme/demo", &files).unwrap().0, files);
    }

    #[test]
    fn incomplete_managed_block_reuses_owners_and_preserves_surrounding_text() {
        let block = render_managed_codeowners_block(&[], &["@ops".into()]).unwrap();
        let mut files = SetupFiles::from([(
            CODEOWNERS_CANONICAL_PATH.into(),
            format!("# before\n{block}# after\n"),
        )]);
        let paths = [CODEOWNERS_CANONICAL_PATH.into(), "tools/check".into()];
        let owners = managed_owners(&files).unwrap();
        assert!(prepare_owners(&mut files, &paths, &owners).unwrap());
        let text = &files[CODEOWNERS_CANONICAL_PATH];
        assert!(text.starts_with("# before\n") && text.ends_with("# after\n"));
        assert!(text.contains("/tools/check @ops"));
        assert_eq!(text.matches(CODEOWNERS_BLOCK_START).count(), 1);
    }
}
