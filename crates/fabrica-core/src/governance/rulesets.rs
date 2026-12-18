use super::{
    ClassAlphabet, DecidablePattern, MAX_DFA_STATES, ParsedPattern, build_valid_path_dfa,
    compile_pattern_dfa, normalize_repo_path, parse_codeowners_pattern, parse_globset_pattern,
    prefixes_provably_disjoint,
};
use crate::config::{FabricaConfig, MergeStrategy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub const DEFAULT_BRANCH_RULESET_NAME: &str = "fabrica-default-branch";
const DEFAULT_BRANCH: &str = "~DEFAULT_BRANCH";
const CONVENTIONAL_COMMIT_PATTERN: &str = r"^(feat|fix|refactor|perf|style|test|docs|build|ops|ci|chore|revert)(\([A-Za-z0-9._/-]+\))?(!)?: [^\s]";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RulesetEnforcement {
    #[default]
    Active,
    Evaluate,
}

#[derive(Debug, Default, Clone)]
pub struct RulesetOptions {
    pub required_checks: Vec<String>,
    pub include_conventional_commits: bool,
    pub enforcement: RulesetEnforcement,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RulesetBuildError {
    #[error("Conventional Commits cannot be required with merge.strategy: merge")]
    MergeCommitPattern,
    #[error("required check context must not be blank")]
    BlankContext,
}

/// Only the canonical builder can produce a payload accepted for provisioning.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct RulesetPayload(Value);

impl RulesetPayload {
    pub const fn as_json(&self) -> &Value {
        &self.0
    }
}

/// Builds the ADR 0021 Section 2 recipe from resolved, validated configuration.
pub fn build_default_branch_ruleset(
    config: &FabricaConfig,
    options: &RulesetOptions,
) -> Result<RulesetPayload, RulesetBuildError> {
    let strategy = config.merge.strategy;
    if strategy == MergeStrategy::Merge && options.include_conventional_commits {
        return Err(RulesetBuildError::MergeCommitPattern);
    }
    let mut rules = vec![
        json!({"type":"deletion"}),
        json!({"type":"non_fast_forward"}),
    ];
    if strategy != MergeStrategy::Merge {
        rules.push(json!({"type":"required_linear_history"}));
    }
    rules.push(json!({
        "type": "pull_request",
        "parameters": {
            "required_approving_review_count": config.review.required_approvals,
            "dismiss_stale_reviews_on_push": true,
            "require_code_owner_review": true,
            "require_last_push_approval": true,
            "required_review_thread_resolution": true,
            "allowed_merge_methods": [strategy]
        }
    }));
    if !options.required_checks.is_empty() {
        let mut checks = Vec::new();
        for context in &options.required_checks {
            if context.trim().is_empty() {
                return Err(RulesetBuildError::BlankContext);
            }
            checks.push(json!({"context":context, "integration_id":null}));
        }
        rules.push(json!({
            "type": "required_status_checks",
            "parameters": {
                "strict_required_status_checks_policy": true,
                "do_not_enforce_on_create": false,
                "required_status_checks": checks
            }
        }));
    }
    if options.include_conventional_commits {
        rules.push(json!({
            "type": "commit_message_pattern",
            "parameters": {
                "name": "Conventional Commits",
                "negate": false,
                "operator": "regex",
                "pattern": CONVENTIONAL_COMMIT_PATTERN
            }
        }));
    }
    Ok(RulesetPayload(json!({
        "name": DEFAULT_BRANCH_RULESET_NAME,
        "target": "branch",
        "enforcement": options.enforcement,
        "bypass_actors": [],
        "conditions": {"ref_name": {"include": [DEFAULT_BRANCH], "exclude": []}},
        "rules": rules
    })))
}

/// Shared projection of effective branch rules and the rules in a per-ID response.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RepositoryRule {
    Deletion,
    Update,
    NonFastForward,
    RequiredLinearHistory,
    PullRequest {
        parameters: PullRequestParameters,
    },
    RequiredStatusChecks {
        parameters: StatusCheckParameters,
    },
    MergeQueue {
        parameters: QueueParameters,
    },
    Workflows,
    CommitMessagePattern,
    FilePathRestriction {
        parameters: FilePathParameters,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QueueParameters {
    #[serde(alias = "mergeMethod")]
    pub merge_method: String,
    #[serde(alias = "mergingStrategy")]
    pub grouping_strategy: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PullRequestParameters {
    pub required_approving_review_count: u8,
    pub dismiss_stale_reviews_on_push: bool,
    pub require_code_owner_review: bool,
    pub require_last_push_approval: bool,
    pub required_review_thread_resolution: bool,
    pub allowed_merge_methods: Option<Vec<MergeStrategy>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StatusCheckParameters {
    pub required_status_checks: Vec<RequiredStatusCheck>,
    pub strict_required_status_checks_policy: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RequiredStatusCheck {
    pub context: String,
    pub integration_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FilePathParameters {
    pub restricted_file_paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RulesetSummary {
    pub id: u64,
    pub name: String,
    pub target: String,
    pub source_type: String,
    pub enforcement: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoRuleset {
    #[serde(flatten)]
    pub summary: RulesetSummary,
    pub conditions: Option<RulesetConditions>,
    pub rules: Vec<RepositoryRule>,
    /// GitHub withholds this field from callers without ruleset write access.
    pub bypass_actors: Option<Vec<BypassActor>>,
}

impl RepoRuleset {
    /// Identify which layer owns a restriction without serializing an incomplete Ruleset.
    pub fn control_summary(&self) -> String {
        self.rules
            .iter()
            .filter_map(|rule| match rule {
                RepositoryRule::Deletion => Some("deletion".into()),
                RepositoryRule::NonFastForward => Some("non_fast_forward".into()),
                RepositoryRule::RequiredLinearHistory => Some("required_linear_history".into()),
                RepositoryRule::PullRequest { parameters } => {
                    let methods = parameters
                        .allowed_merge_methods
                        .as_ref()
                        .filter(|methods| !methods.is_empty())
                        .map_or_default(|methods| {
                            format!(", allowed_merge_methods={}", json!(methods))
                        });
                    Some(format!(
                        "pull_request (approvals={}{methods})",
                        parameters.required_approving_review_count
                    ))
                }
                RepositoryRule::RequiredStatusChecks { parameters } => Some(format!(
                    "required_status_checks: {}",
                    parameters
                        .required_status_checks
                        .iter()
                        .map(RequiredStatusCheck::description)
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl RequiredStatusCheck {
    fn description(&self) -> String {
        let source = self
            .integration_id
            .map_or_else(|| "Any source".into(), |id| format!("integration_id={id}"));
        format!("{:?} ({source})", self.context)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct BypassActor {
    pub actor_type: String,
    pub actor_id: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RulesetConditions {
    pub ref_name: Option<RefNameCondition>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RefNameCondition {
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

impl RefNameCondition {
    pub fn covers_default_branch(&self, default_branch: &str) -> bool {
        let head = format!("refs/heads/{default_branch}");
        let matches = |pattern: &String| {
            matches!(pattern.as_str(), DEFAULT_BRANCH | "~ALL")
                || globset::GlobBuilder::new(pattern)
                    .literal_separator(true)
                    .build()
                    .is_ok_and(|glob| glob.compile_matcher().is_match(&head))
        };
        self.include.iter().any(matches) && !self.exclude.iter().any(matches)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RulesetAudit {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub details: Vec<String>,
}

/// Tier 1: evaluate all active rules together, including inherited policies.
pub fn audit_branch_rules(config: &FabricaConfig, rules: &[RepositoryRule]) -> RulesetAudit {
    audit_effective_rules(config, rules, None)
}

pub(crate) fn audit_effective_rules(
    config: &FabricaConfig,
    rules: &[RepositoryRule],
    onboard_checks: Option<&[String]>,
) -> RulesetAudit {
    let mut audit = RulesetAudit::default();
    if rules.is_empty() && onboard_checks.is_none() {
        audit.errors.push("No active default-branch rules. Migrate classic Branch Protection to Repository Rulesets with fabrica init --provision-ruleset or --print-ruleset.".into());
        return audit;
    }
    let strategy = config.merge.strategy;
    let mut deletion = false;
    let mut non_fast_forward = false;
    let mut linear = false;
    let mut reviews = Vec::new();
    let mut missing: BTreeSet<_> = onboard_checks.into_iter().flatten().collect();
    for rule in rules {
        match rule {
            RepositoryRule::Deletion => deletion = true,
            RepositoryRule::NonFastForward => non_fast_forward = true,
            RepositoryRule::RequiredLinearHistory => linear = true,
            RepositoryRule::PullRequest { parameters } => reviews.push(parameters),
            RepositoryRule::RequiredStatusChecks { parameters } => {
                for check in &parameters.required_status_checks {
                    missing.remove(&check.context);
                    audit.check_source(check, onboard_checks);
                }
            }
            RepositoryRule::CommitMessagePattern if strategy == MergeStrategy::Merge => {
                audit
                    .warnings
                    .push("commit_message_pattern may reject merge.strategy: merge commits".into());
            }
            RepositoryRule::CommitMessagePattern => {
                audit
                    .details
                    .push("Optional commit_message_pattern is active".into());
            }
            RepositoryRule::FilePathRestriction { .. }
            | RepositoryRule::Update
            | RepositoryRule::MergeQueue { .. }
            | RepositoryRule::Workflows
            | RepositoryRule::Other => {}
        }
    }
    for (name, present) in [
        ("deletion", deletion),
        ("non_fast_forward", non_fast_forward),
        ("pull_request", !reviews.is_empty()),
    ] {
        if !present {
            audit
                .errors
                .push(format!("Missing active {name} rule: add {name}"));
        }
    }
    if strategy == MergeStrategy::Merge && linear {
        audit.errors.push(
            "required_linear_history=true conflicts with merge.strategy: merge; keep linear history and review a compatible strategy in the setup PR".into(),
        );
    } else if strategy != MergeStrategy::Merge && !linear {
        audit.errors.push(format!(
            "required_linear_history=false -> true: add required_linear_history for merge.strategy: {}",
            json!(strategy)
        ));
    }
    if !reviews.is_empty() || onboard_checks.is_some() {
        audit.check_reviews(config, &reviews);
    }
    for context in missing {
        audit.errors.push(format!(
            "Missing required CI context {context:?}: confirm its producer, then append it to required_status_checks"
        ));
    }
    audit
}

impl RulesetAudit {
    fn check_source(&mut self, check: &RequiredStatusCheck, onboard_checks: Option<&[String]>) {
        if check.context.starts_with("fabrica/")
            && let Some(id) = check.integration_id
        {
            let message = format!(
                "{} pins integration_id={id}; multi-App checks require Any source (null)",
                check.context
            );
            if onboard_checks.is_some() {
                self.errors.push(format!(
                    "{message}; refer this source conflict to the policy owner for manual review"
                ));
            } else {
                self.warnings.push(message);
            }
        } else if let Some(required) = onboard_checks {
            let extra = !required.contains(&check.context);
            if extra || check.integration_id.is_some() {
                let kind = if extra { "additional" } else { "required" };
                self.details.push(format!(
                    "Compatible: preserve {kind} CI context {}",
                    check.description()
                ));
            }
        }
    }

    fn check_reviews(&mut self, config: &FabricaConfig, reviews: &[&PullRequestParameters]) {
        // Layered rules combine requirements, but every policy must permit the merge method.
        for (field, enforced) in [
            (
                "require_code_owner_review",
                reviews.iter().any(|p| p.require_code_owner_review),
            ),
            (
                "dismiss_stale_reviews_on_push",
                reviews.iter().any(|p| p.dismiss_stale_reviews_on_push),
            ),
            (
                "require_last_push_approval",
                reviews.iter().any(|p| p.require_last_push_approval),
            ),
            (
                "required_review_thread_resolution",
                reviews.iter().any(|p| p.required_review_thread_resolution),
            ),
        ] {
            if !enforced {
                self.errors
                    .push(format!("pull_request.{field}=false -> true"));
            }
        }
        let count = reviews
            .iter()
            .map(|p| p.required_approving_review_count)
            .max()
            .unwrap_or(0);
        let required = config.review.required_approvals;
        if count != required {
            let message = format!(
                "pull_request.required_approving_review_count={count} (review.required_approvals={required})"
            );
            if count < required {
                self.errors.push(format!("{message}: raise to {required}"));
            } else {
                self.warnings.push(format!(
                    "{message}: compatible, preserve stricter approvals"
                ));
            }
        }
        let strategy = config.merge.strategy;
        if reviews.is_empty() {
            self.errors.push(format!(
                "Set pull_request.allowed_merge_methods to [{}] for the new rule",
                json!(strategy)
            ));
        }
        for methods in reviews
            .iter()
            .filter_map(|p| p.allowed_merge_methods.as_ref())
        {
            if !methods.is_empty() && !methods.contains(&strategy) {
                self.errors.push(format!(
                    "pull_request.allowed_merge_methods={} excludes merge.strategy: {}; review a strategy permitted by every policy in the setup PR",
                    json!(methods), json!(strategy)
                ));
            }
        }
    }

    /// Tier 2 is advisory. Supply the union of configured and trusted GitHub App IDs.
    pub fn inspect_ruleset(
        &mut self,
        ruleset: &RepoRuleset,
        default_branch: &str,
        reserved_paths: &[String],
        agent_app_ids: &[u64],
    ) {
        let summary = &ruleset.summary;
        if summary.enforcement == "disabled"
            || !matches!(summary.target.as_str(), "branch" | "push")
        {
            return;
        }
        let label = format!("{} ({})", summary.name, summary.id);
        if summary.enforcement == "evaluate" {
            self.warnings
                .push(format!("{label}: enforcement is evaluate, not active"));
        }
        if summary.target == "push" {
            for rule in &ruleset.rules {
                if let RepositoryRule::FilePathRestriction { parameters } = rule {
                    for restricted in &parameters.restricted_file_paths {
                        self.check_push_path(&label, restricted, reserved_paths);
                    }
                }
            }
            return;
        }
        let Some(refs) = ruleset
            .conditions
            .as_ref()
            .and_then(|c| c.ref_name.as_ref())
        else {
            self.details.push(format!(
                "{label}: default-branch scope unavailable (no ref_name condition)"
            ));
            return;
        };
        if refs.include.iter().any(|s| s == "~ALL")
            && ruleset
                .rules
                .iter()
                .any(|r| matches!(r, RepositoryRule::CommitMessagePattern))
        {
            self.warnings.push(format!(
                "{label}: commit_message_pattern targets ~ALL and may block feature-branch sync"
            ));
        }
        if !refs.covers_default_branch(default_branch) {
            return;
        }
        let Some(actors) = &ruleset.bypass_actors else {
            self.details.push(format!(
                "{label}: bypass_actors inspection unavailable without ruleset write access"
            ));
            return;
        };
        self.details
            .push(format!("{label}: verified {} bypass_actors", actors.len()));
        for actor in actors {
            match (actor.actor_type.as_str(), actor.actor_id) {
                ("Integration", Some(id)) if agent_app_ids.contains(&id) => {
                    self.warnings.push(format!(
                        "{label}: agent App {id} can bypass default-branch rules"
                    ));
                }
                ("RepositoryRole", Some(4)) => {
                    self.warnings.push(format!(
                        "{label}: RepositoryRole Write (4) can bypass default-branch rules"
                    ));
                }
                _ => {}
            }
        }
    }

    fn check_push_path(&mut self, label: &str, restricted: &str, reserved_paths: &[String]) {
        for reserved in reserved_paths {
            let overlap = match push_path_overlap(restricted, reserved) {
                Some(false) => continue,
                Some(true) => "overlaps",
                None => "may overlap",
            };
            self.warnings.push(format!("{label}: file_path_restriction '{restricted}' {overlap} reserved path '{reserved}' and may block feature-branch pushes"));
        }
    }
}

/// Intersect path languages, not just current files. Push globs use pathname-aware `*`,
/// unlike reserved globs. Unsupported patterns or DFA limits give a possible overlap.
fn push_path_overlap(restricted: &str, reserved: &str) -> Option<bool> {
    let restricted = normalize_repo_path(restricted);
    let reserved = normalize_repo_path(reserved);
    let ParsedPattern::Decidable(reserved) = parse_globset_pattern(&reserved) else {
        return None;
    };
    let push = match parse_codeowners_pattern(&format!("/{restricted}")) {
        ParsedPattern::Decidable(DecidablePattern::All) if restricted == "*" => {
            DecidablePattern::RootDirSingleLevelBasenameSuffix {
                dir: Vec::new(),
                suffix: String::new(),
            }
        }
        ParsedPattern::Decidable(pattern) => pattern,
        ParsedPattern::Indeterminate => return None,
    };
    if prefixes_provably_disjoint(push.root_literal_prefix(), reserved.root_literal_prefix()) {
        return Some(false);
    }
    let mut chars = BTreeSet::new();
    push.collect_literal_chars(&mut chars);
    reserved.collect_literal_chars(&mut chars);
    let alphabet = ClassAlphabet::from_chars(&chars);
    let push = compile_pattern_dfa(&push, &alphabet).ok()?;
    let reserved = compile_pattern_dfa(&reserved, &alphabet).ok()?;
    let valid = build_valid_path_dfa(&alphabet).ok()?;
    let overlap = push
        .intersect(&reserved, MAX_DFA_STATES)
        .ok()?
        .intersect(&valid, MAX_DFA_STATES)
        .ok()?;
    Some(!overlap.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn audit(config: &FabricaConfig, rules: &serde_json::Value) -> RulesetAudit {
        audit_branch_rules(
            config,
            &serde_json::from_value::<Vec<RepositoryRule>>(rules.clone()).unwrap(),
        )
    }

    #[test]
    fn ruleset_recipe_round_trips_each_strategy_and_rejects_merge_commit_pattern() {
        let mut config = FabricaConfig::default();
        config.review.required_approvals = 2;
        for strategy in [
            MergeStrategy::Squash,
            MergeStrategy::Rebase,
            MergeStrategy::Merge,
        ] {
            config.merge.strategy = strategy;
            let payload =
                build_default_branch_ruleset(&config, &RulesetOptions::default()).unwrap();
            let body = payload.as_json();
            assert_eq!(body["name"], "fabrica-default-branch");
            assert_eq!(body["target"], "branch");
            assert_eq!(body["enforcement"], "active");
            assert_eq!(body["bypass_actors"], json!([]));
            assert_eq!(
                body["conditions"],
                json!({"ref_name":{"include":["~DEFAULT_BRANCH"],"exclude":[]}})
            );
            let rules = body["rules"].as_array().unwrap();
            assert_eq!(
                rules.iter().any(|r| r["type"] == "required_linear_history"),
                strategy != MergeStrategy::Merge
            );
            let pr = &rules.last().unwrap()["parameters"];
            assert_eq!(pr["required_approving_review_count"], 2);
            assert_eq!(pr["allowed_merge_methods"], json!([strategy]));
            assert_eq!(audit(&config, &body["rules"]), RulesetAudit::default());
        }
        let options = RulesetOptions {
            include_conventional_commits: true,
            ..RulesetOptions::default()
        };
        assert!(build_default_branch_ruleset(&config, &options).is_err());
    }

    #[test]
    fn ruleset_optional_checks_and_enterprise_pattern_are_advisory() {
        let mut config = FabricaConfig::default();
        let options = RulesetOptions {
            required_checks: vec!["ci".into(), "fabrica/local-check".into()],
            enforcement: RulesetEnforcement::Evaluate,
            include_conventional_commits: true,
        };
        let payload = build_default_branch_ruleset(&config, &options).unwrap();
        assert_eq!(payload.as_json()["enforcement"], "evaluate");
        let mut rules = payload.as_json()["rules"].clone();
        assert_eq!(
            rules[4]["parameters"]["strict_required_status_checks_policy"],
            true
        );
        assert_eq!(rules[4]["parameters"]["do_not_enforce_on_create"], false);
        assert_eq!(
            rules[4]["parameters"]["required_status_checks"][1],
            json!({"context":"fabrica/local-check","integration_id":null})
        );
        let pattern = &rules[5]["parameters"];
        assert_eq!(rules[5]["type"], "commit_message_pattern");
        let regex = regex::Regex::new(pattern["pattern"].as_str().unwrap()).unwrap();
        assert!(regex.is_match("feat(core)!: change behavior"));
        assert!(!regex.is_match("Merge branch 'trunk'"));
        let report = audit(&config, &rules);
        assert!(report.warnings.is_empty(), "{report:?}");
        assert!(report.details[0].contains("commit_message_pattern"));
        for check in rules[4]["parameters"]["required_status_checks"]
            .as_array_mut()
            .unwrap()
        {
            check["integration_id"] = json!(17);
        }
        let report = audit(&config, &rules);
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("fabrica/local-check"));
        config.merge.strategy = MergeStrategy::Merge;
        let report = audit(&config, &rules);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("commit_message_pattern"))
        );
        for field in ["required_linear_history", "allowed_merge_methods"] {
            assert!(report.errors.iter().any(|e| e.contains(field)));
        }
    }

    #[test]
    fn ruleset_effective_protection_requires_all_core_rules_across_inherited_policies() {
        let mut config = FabricaConfig::default();
        let payload = build_default_branch_ruleset(&config, &RulesetOptions::default()).unwrap();
        let rules = &payload.as_json()["rules"];
        assert!(audit(&config, &json!([])).errors[0].contains("--provision-ruleset"));
        for i in 0..4 {
            let mut partial = rules.clone();
            let removed = partial.as_array_mut().unwrap().remove(i);
            assert!(
                audit(&config, &partial)
                    .errors
                    .iter()
                    .any(|e| e.contains(removed["type"].as_str().unwrap()))
            );
        }
        for key in [
            "require_code_owner_review",
            "dismiss_stale_reviews_on_push",
            "require_last_push_approval",
            "required_review_thread_resolution",
        ] {
            let mut weak = rules.clone();
            weak[3]["parameters"][key] = json!(false);
            assert!(audit(&config, &weak).errors.iter().any(|e| e.contains(key)));
            weak.as_array_mut().unwrap().push(rules[3].clone());
            assert_eq!(audit(&config, &weak), RulesetAudit::default());
        }
        config.review.required_approvals = 2;
        assert!(
            audit(&config, rules)
                .errors
                .iter()
                .any(|e| e.contains("required_approving_review_count"))
        );
        let mut layered = rules.clone();
        layered.as_array_mut().unwrap().push(rules[3].clone());
        layered[4]["parameters"]["required_approving_review_count"] = json!(2);
        layered[4]["parameters"]["allowed_merge_methods"] = json!(["rebase"]);
        let report = audit(&config, &layered);
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("allowed_merge_methods"));
        config.review.required_approvals = 1;
        assert!(
            audit(&config, &layered)
                .warnings
                .iter()
                .any(|w| w.contains("required_approving_review_count"))
        );
    }

    #[test]
    fn ruleset_allows_omitted_null_and_empty_allowed_merge_methods_in_inherited_pull_request_rules()
    {
        let config = FabricaConfig::default();
        let payload = build_default_branch_ruleset(&config, &RulesetOptions::default()).unwrap();
        let base_rules = &payload.as_json()["rules"];

        for extra_pr in [
            json!({"type": "pull_request", "parameters": {"required_approving_review_count": 1}}),
            json!({"type": "pull_request", "parameters": {"allowed_merge_methods": null}}),
            json!({"type": "pull_request", "parameters": {"allowed_merge_methods": []}}),
        ] {
            let mut layered = base_rules.clone();
            layered.as_array_mut().unwrap().push(extra_pr);
            assert_eq!(audit(&config, &layered), RulesetAudit::default());
        }

        let mut single_null = base_rules.clone();
        single_null[3]["parameters"]["allowed_merge_methods"] = json!(null);
        assert_eq!(audit(&config, &single_null), RulesetAudit::default());

        let mut single_omitted = base_rules.clone();
        single_omitted[3]["parameters"]
            .as_object_mut()
            .unwrap()
            .remove("allowed_merge_methods");
        assert_eq!(audit(&config, &single_omitted), RulesetAudit::default());
    }

    fn inspect(detail: &serde_json::Value) -> RulesetAudit {
        let mut report = RulesetAudit::default();
        report.inspect_ruleset(
            &serde_json::from_value(detail.clone()).unwrap(),
            "trunk",
            &[".fabrica/**".into(), "**/AGENTS.md".into()],
            &[42],
        );
        assert!(report.errors.is_empty(), "{report:?}");
        report
    }

    #[test]
    fn ruleset_bypasses_distinguish_hidden_empty_and_agent_or_write_role() {
        let mut detail = json!({"id":9,"name":"protected","source_type":"Organization","target":"branch",
            "conditions":{"ref_name":{"include":["~DEFAULT_BRANCH"],"exclude":[]}},"enforcement":"active","rules":[]});
        let report = inspect(&detail);
        assert!(report.warnings.is_empty(), "{report:?}");
        assert!(report.details[0].contains("unavailable"));
        detail["bypass_actors"] = json!([]);
        assert!(inspect(&detail).details[0].contains("verified 0 bypass_actors"));
        detail["bypass_actors"] = json!([
            {"actor_type":"Integration","actor_id":42}, {"actor_type":"Integration","actor_id":43},
            {"actor_type":"RepositoryRole","actor_id":4}, {"actor_type":"RepositoryRole","actor_id":5},
            {"actor_type":"OrganizationAdmin","actor_id":null}
        ]);
        let report = inspect(&detail);
        assert_eq!(report.warnings.len(), 2);
        assert!(report.warnings.iter().any(|w| w.contains("42")));
        assert!(report.warnings.iter().any(|w| w.contains("Write")));
        detail["conditions"]["ref_name"] =
            json!({"include":["~ALL"],"exclude":["refs/heads/trunk"]});
        assert_eq!(inspect(&detail), RulesetAudit::default());
    }

    #[test]
    fn ruleset_deep_inspection_flags_evaluation_all_branches_and_overlapping_push_globs() {
        let mut detail = json!({"id":7,"name":"trial","source_type":"Repository","target":"branch",
            "conditions":{"ref_name":{"include":["~ALL"],"exclude":[]}},"enforcement":"evaluate",
            "rules":[{"type":"commit_message_pattern"}]});
        let report = inspect(&detail);
        assert!(report.warnings.iter().any(|w| w.contains("evaluate")));
        assert!(report.warnings.iter().any(|w| w.contains("~ALL")));
        detail["target"] = json!("push");
        detail["enforcement"] = json!("active");
        detail["conditions"] = json!(null);
        detail["rules"] = json!([{"type":"file_path_restriction","parameters":{
            "restricted_file_paths":[".fabrica/*.yml", "nested/AGENTS.md", "assets/*.png"]
        }}]);
        let report = inspect(&detail);
        assert_eq!(report.warnings.len(), 2);
        assert!(report.warnings.iter().any(|w| w.contains(".fabrica/*.yml")));
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("nested/AGENTS.md"))
        );
        detail["enforcement"] = json!("disabled");
        assert_eq!(inspect(&detail), RulesetAudit::default());
    }

    #[test]
    fn ruleset_push_path_overlap_treats_literal_paths_without_trailing_slash_as_directories() {
        assert_eq!(push_path_overlap(".fabrica", ".fabrica/**"), Some(true));
        assert_eq!(
            push_path_overlap(".github/workflows", ".github/workflows/**"),
            Some(true)
        );
        assert_eq!(
            push_path_overlap(".github", ".github/CODEOWNERS"),
            Some(true)
        );
        assert_eq!(push_path_overlap("**/.fabrica", ".fabrica/**"), Some(true));
        assert_eq!(push_path_overlap("docs", ".fabrica/**"), Some(false));
        assert_eq!(push_path_overlap("docs", ".github/CODEOWNERS"), Some(false));

        let detail = json!({
            "id": 11,
            "name": "push-dirs",
            "source_type": "Repository",
            "target": "push",
            "enforcement": "active",
            "rules": [{
                "type": "file_path_restriction",
                "parameters": {
                    "restricted_file_paths": [".fabrica", ".github", "docs"]
                }
            }]
        });
        let mut report = RulesetAudit::default();
        report.inspect_ruleset(
            &serde_json::from_value(detail).unwrap(),
            "trunk",
            &[".fabrica/**".into(), ".github/CODEOWNERS".into()],
            &[],
        );
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.warnings.len(), 2, "{report:?}");
        assert!(report.warnings.iter().any(|w| w.contains("'.fabrica'")));
        assert!(report.warnings.iter().any(|w| w.contains("'.github'")));
    }
}
