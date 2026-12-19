use crate::secret::SecretRedactor;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

pub mod onboard;

pub const BACKLOG_ISSUE_TITLE: &str = "Backlog";
pub const BACKLOG_ISSUE_LABEL: &str = "fabrica:backlog";

/// Canonical ADR 0002 GitHub label specification provisioned by `fabrica init`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LabelSpec {
    pub name: &'static str,
    pub color: &'static str,
    pub description: &'static str,
}

/// Complete ADR 0002 coordination label set (kept aligned with `tools/setup`).
pub const ADR_0002_LABELS: &[LabelSpec] = &[
    LabelSpec {
        name: "fabrica:backlog",
        color: "1d76db",
        description: "Identifies the open central Backlog Issue",
    },
    LabelSpec {
        name: crate::agent::LABEL_PENDING,
        color: "0e8a16",
        description: "Indexes pull requests awaiting delivery reconciliation",
    },
    LabelSpec {
        name: "needs-review",
        color: "fbca04",
        description: "Pull request awaits Stage 4 peer review",
    },
    LabelSpec {
        name: "needs-clarification",
        color: "d93f0b",
        description: "Specification needs human answers or decomposition before claiming",
    },
    LabelSpec {
        name: "needs-decomposition",
        color: "7057ff",
        description: "Request agent-assisted issue decomposition",
    },
    LabelSpec {
        name: "needs-human",
        color: "b60205",
        description: "Requires human intervention, close confirmation, or manual merge",
    },
    LabelSpec {
        name: "needs-triage",
        color: "5319e7",
        description: "New or follow-up issue awaiting human triage before entering backlog",
    },
    LabelSpec {
        name: "require-human-merge",
        color: "e99695",
        description: "Forces Stage 6 to stop at the human merge gate before merging",
    },
    LabelSpec {
        name: "blocked",
        color: "6e7781",
        description: "Issue is blocked and excluded from autonomous agent claiming",
    },
];

/// Canonical initial body for the central Backlog Issue (ADR 0004).
pub const STARTER_BACKLOG_ISSUE_BODY: &str = "\
Prioritized work queue for Fabrica Issue Agents. Humans maintain row order and prerequisites; Issue Agents update the `Owner` and `Outcome` columns under the `refs/fabrica/locks/backlog` lock.

| # | Work item | Subsystems | Owner | Outcome | Prerequisite |
|---|-----------|------------|-------|---------|--------------|
";

/// A starter repository file scaffolded idempotently by `fabrica init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarterFile {
    pub relative_path: &'static str,
    pub content: String,
}

const STARTER_CONFIG_TEMPLATE: &str = include_str!("../templates/config.yml");
const STARTER_REPO_DEFAULT_LINE: &str =
    "repo: null # Optional owner/name; defaults to local git origin / gh repo view";
const STARTER_ISSUE_TEMPLATE_CONFIG: &str = include_str!("../templates/issue-templates/config.yml");
const STARTER_WORK_ITEM_TEMPLATE: &str = include_str!("../templates/issue-templates/work-item.yml");
const STARTER_BUG_REPORT_TEMPLATE: &str =
    include_str!("../templates/issue-templates/bug-report.yml");
const STARTER_ADR_PROPOSAL_TEMPLATE: &str =
    include_str!("../templates/issue-templates/adr-proposal.yml");

/// Generates a starter `.fabrica/config.yml` (`version: 1`) matching ADRs 0002–0005.
pub fn starter_config_yml(repo: Option<&str>) -> String {
    match repo.map(str::trim).filter(|r| !r.is_empty()) {
        Some(r) => {
            STARTER_CONFIG_TEMPLATE.replacen(STARTER_REPO_DEFAULT_LINE, &format!("repo: {r}"), 1)
        }
        None => STARTER_CONFIG_TEMPLATE.to_string(),
    }
}

/// Returns the complete set of starter files provisioned idempotently by `fabrica init`.
pub fn starter_repository_files(repo: Option<&str>) -> Vec<StarterFile> {
    vec![
        StarterFile {
            relative_path: ".fabrica/config.yml",
            content: starter_config_yml(repo),
        },
        StarterFile {
            relative_path: ".github/ISSUE_TEMPLATE/config.yml",
            content: STARTER_ISSUE_TEMPLATE_CONFIG.to_string(),
        },
        StarterFile {
            relative_path: ".github/ISSUE_TEMPLATE/work-item.yml",
            content: STARTER_WORK_ITEM_TEMPLATE.to_string(),
        },
        StarterFile {
            relative_path: ".github/ISSUE_TEMPLATE/bug-report.yml",
            content: STARTER_BUG_REPORT_TEMPLATE.to_string(),
        },
        StarterFile {
            relative_path: ".github/ISSUE_TEMPLATE/adr-proposal.yml",
            content: STARTER_ADR_PROPOSAL_TEMPLATE.to_string(),
        },
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitActionStatus {
    Created,
    AlreadyExists,
    Updated,
    WouldCreate,
    WouldUpdate,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitItemReport {
    pub category: String,
    pub target: String,
    pub status: InitActionStatus,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitReport {
    pub ok: bool,
    pub dry_run: bool,
    pub target_repo: Option<String>,
    pub target_dir: String,
    pub items: Vec<InitItemReport>,
}

impl InitReport {
    pub fn render_json(&self, redactor: &SecretRedactor) -> String {
        let raw = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        redactor.redact(&raw)
    }

    pub fn render_pretty(&self, redactor: &SecretRedactor) -> String {
        let mut out = String::new();
        let mode = if self.dry_run { " (dry-run)" } else { "" };
        let _ = writeln!(out, "fabrica init{mode}");
        if let Some(repo) = &self.target_repo {
            let _ = writeln!(out, "  repository: {repo}");
        }
        let _ = writeln!(out, "  directory:  {}", self.target_dir);
        let _ = writeln!(out);

        for item in &self.items {
            let tag = match item.status {
                InitActionStatus::Created => "CREATE",
                InitActionStatus::AlreadyExists => "OK    ",
                InitActionStatus::Updated => "UPDATE",
                InitActionStatus::WouldCreate => "PLAN+ ",
                InitActionStatus::WouldUpdate => "PLAN~ ",
                InitActionStatus::Skipped => "SKIP  ",
                InitActionStatus::Failed => "FAIL  ",
            };
            let _ = writeln!(
                out,
                "  [{tag}] {}: {} — {}",
                item.category, item.target, item.message
            );
        }

        let _ = writeln!(
            out,
            "\nResult: {}",
            if self.ok {
                if self.dry_run {
                    "DRY-RUN COMPLETE"
                } else {
                    "INITIALIZED"
                }
            } else {
                "FAILED"
            }
        );

        redactor.redact(&out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backlog::parse_backlog_document;
    use crate::config::{CliOverrides, EnvOverrides, FabricaConfig};

    #[test]
    fn starter_config_parses_cleanly_as_valid_version1_config() {
        assert!(
            STARTER_CONFIG_TEMPLATE.contains(STARTER_REPO_DEFAULT_LINE),
            "templates/config.yml must retain the default repo line for substitution"
        );

        let yaml = starter_config_yml(Some("acme/demo"));
        let cfg = FabricaConfig::load_from_yaml_str(
            Some(&yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .expect("starter config must parse cleanly");
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.repo.as_deref(), Some("acme/demo"));
        assert_eq!(cfg.backlog.label, BACKLOG_ISSUE_LABEL);
        assert_eq!(cfg.checks.local_command, None);
        assert_eq!(
            cfg.merge.require_human_paths,
            vec![".fabrica/**", ".github/CODEOWNERS", ".github/workflows/**"]
        );

        let default_yaml = starter_config_yml(None);
        let default_cfg = FabricaConfig::load_from_yaml_str(
            Some(&default_yaml),
            &EnvOverrides::default(),
            &CliOverrides::default(),
        )
        .expect("null-repo config must parse");
        let mut expected = FabricaConfig::default();
        expected.checks.local_command = None;
        assert_eq!(default_cfg, expected);

        assert_eq!(starter_config_yml(Some("   ")), default_yaml);
    }

    #[test]
    fn starter_backlog_body_parses_as_valid_empty_adr0004_table() {
        let parsed = parse_backlog_document(STARTER_BACKLOG_ISSUE_BODY, Some("acme/demo"))
            .expect("starter backlog body must parse");
        assert_eq!(parsed.rows.len(), 0);
    }

    #[test]
    fn coordination_labels_match_shell_setup() {
        let setup = include_str!("../../../tools/setup");
        for label in ADR_0002_LABELS {
            assert!(setup.contains(&format!(
                "\"{}|{}|{}\"",
                label.name, label.color, label.description
            )));
        }
    }

    #[test]
    fn adr_0002_labels_contain_all_coordination_labels() {
        let names: Vec<&str> = ADR_0002_LABELS.iter().map(|l| l.name).collect();
        assert_eq!(
            names,
            vec![
                "fabrica:backlog",
                "fabrica:pending",
                "needs-review",
                "needs-clarification",
                "needs-decomposition",
                "needs-human",
                "needs-triage",
                "require-human-merge",
                "blocked",
            ]
        );
    }

    #[test]
    fn starter_files_include_config_and_issue_templates_with_needs_triage() {
        let files = starter_repository_files(None);
        let paths: Vec<&str> = files.iter().map(|f| f.relative_path).collect();
        assert!(paths.contains(&".fabrica/config.yml"));
        assert!(paths.contains(&".github/ISSUE_TEMPLATE/config.yml"));
        assert!(paths.contains(&".github/ISSUE_TEMPLATE/work-item.yml"));
        assert!(paths.contains(&".github/ISSUE_TEMPLATE/bug-report.yml"));
        assert!(paths.contains(&".github/ISSUE_TEMPLATE/adr-proposal.yml"));

        for f in &files {
            if f.relative_path.ends_with("-item.yml")
                || f.relative_path.ends_with("-report.yml")
                || f.relative_path.ends_with("-proposal.yml")
            {
                assert!(
                    f.content.contains("needs-triage"),
                    "{} must default to needs-triage",
                    f.relative_path
                );
            }
        }
    }
}
