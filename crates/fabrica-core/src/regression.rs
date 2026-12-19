//! Maintainer attestations on the original delivery's PR conversation (ADR 0032).
use crate::attempt::is_valid_sha40;
use crate::marker::{strip_non_executable_markdown, strip_up_to_three_spaces};
use crate::merge_ci::VerifiedMerge;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const REGRESSION_WINDOW: Duration = Duration::days(7);
pub const REGRESSION_BATCH: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Reproducer(String),
    VerifiedFix(String),
    Withdraw,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub comment_id: u64,
    pub actor: String,
    pub at: DateTime<Utc>,
    pub incident: String,
    pub decision: Decision,
}

/// Only a standalone command is actionable. A malformed command from a maintainer
/// is distinct from ordinary discussion: it cannot establish a covered negative.
pub enum Command {
    Discussion,
    Unresolved,
    Valid {
        incident: String,
        decision: Decision,
    },
}

pub fn parse_command(body: &str, merge: &VerifiedMerge) -> Command {
    const PREFIX: &str = "/fabrica-regression";
    let body = body.trim_end_matches(['\r', '\n']);
    let invokes_command = strip_non_executable_markdown(body)
        .into_iter()
        .filter_map(|line| strip_up_to_three_spaces(line.text))
        .any(|text| text.split(|c: char| c.is_ascii_whitespace()).next() == Some(PREFIX));
    if !invokes_command {
        return Command::Discussion;
    }
    if body.contains(['\r', '\n']) {
        return Command::Unresolved;
    }
    let fields: Vec<_> = body.split_ascii_whitespace().collect();
    let [PREFIX, action, target, sha, incident, rest @ ..] = fields.as_slice() else {
        return Command::Unresolved;
    };
    if *target != format!("{}#{}", merge.key.repo, merge.key.pr_number)
        || *sha != merge.sha
        || incident.len() > 64
        || !incident.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !incident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Command::Unresolved;
    }
    let decision = match (*action, rest) {
        ("withdraw", []) => Decision::Withdraw,
        ("confirm", [proof]) => {
            let Some((kind, commit)) = proof.split_once('=') else {
                return Command::Unresolved;
            };
            if !is_valid_sha40(commit) || commit == merge.sha {
                return Command::Unresolved;
            }
            match kind {
                "reproducer" => Decision::Reproducer(commit.into()),
                "verified-fix" => Decision::VerifiedFix(commit.into()),
                _ => return Command::Unresolved,
            }
        }
        _ => return Command::Unresolved,
    };
    Command::Valid {
        incident: incident.to_ascii_uppercase(),
        decision,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Immature,
    Missing,
    Covered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegressionEvidence {
    pub delivery: VerifiedMerge,
    pub reports: Vec<Report>,
    pub source_through: Option<DateTime<Utc>>,
}

impl RegressionEvidence {
    pub fn coverage_at(&self, cutoff: DateTime<Utc>) -> Coverage {
        let deadline = self.delivery.merged_at + REGRESSION_WINDOW;
        if cutoff < deadline {
            Coverage::Immature
        } else if self
            .source_through
            .is_some_and(|through| through >= deadline)
        {
            Coverage::Covered
        } else {
            Coverage::Missing
        }
    }

    /// No recorded confirmation, not proof of absence of defects.
    pub fn covered_negative_at(&self, cutoff: DateTime<Utc>) -> bool {
        self.coverage_at(cutoff) == Coverage::Covered && self.confirmed().next().is_none()
    }

    /// GitHub comment IDs break ties within a second. A late withdrawal revises
    /// the original incident; a late confirmation cannot create or reopen one.
    fn latest(&self) -> impl Iterator<Item = &Report> {
        let start = self.delivery.merged_at;
        let mut latest = BTreeMap::<&str, &Report>::new();
        for report in &self.reports {
            if report.at >= start
                && (report.at < start + REGRESSION_WINDOW || report.decision == Decision::Withdraw)
                && latest
                    .get(report.incident.as_str())
                    .is_none_or(|old| (old.at, old.comment_id) < (report.at, report.comment_id))
            {
                latest.insert(&report.incident, report);
            }
        }
        latest.into_values()
    }

    pub fn confirmed(&self) -> impl Iterator<Item = &Report> {
        self.latest()
            .filter(|report| report.decision != Decision::Withdraw)
    }

    pub fn withdrawn(&self) -> impl Iterator<Item = &Report> {
        self.latest()
            .filter(|report| report.decision == Decision::Withdraw)
    }
}

#[derive(Debug, Clone)]
pub struct RegressionUpdate {
    pub checked_at: DateTime<Utc>,
    pub next_check: DateTime<Utc>,
    pub evidence: RegressionEvidence,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge_ci::MergeKey;

    #[test]
    fn requires_one_exact_scoped_attestation_not_markdown_or_a_fix_alone() {
        let merge = VerifiedMerge {
            key: MergeKey {
                repo: "sample/widget".into(),
                pr_number: 7,
            },
            default_branch: "stable".into(),
            sha: "a".repeat(40),
            first_parent: "b".repeat(40),
            merged_by: "operator".into(),
            merged_at: DateTime::UNIX_EPOCH,
        };
        let command = format!(
            "/fabrica-regression confirm sample/widget#7 {} inc-1 verified-fix={}",
            merge.sha,
            "c".repeat(40)
        );
        for example in [
            format!("> {command}"),
            format!("    {command}"),
            format!("Example:\n\t{command}"),
            format!("Example:\n    {command}"),
            format!("Example:\n> {command}"),
            format!("```\n{command}\n```"),
            format!("<!--\n{command}\n-->"),
            format!("Example: {command}"),
            command.replace("/fabrica-regression", "/fabrica-regressions"),
            "Regression fixed in #8".into(),
        ] {
            assert!(matches!(
                parse_command(&example, &merge),
                Command::Discussion
            ));
        }
        for invalid in [
            format!("{command}\n{command}"),
            format!("Confirmed locally:\n{command}"),
            format!("{command}\r\nMore details"),
            format!("Note:\n   {command}"),
            command.replace(" verified-fix=", "\nverified-fix="),
            "/fabrica-regression".into(),
            command.replace("sample/", "another/"),
            command.replace("#7", "#8"),
            command.replace(&merge.sha, &merge.first_parent),
            command.replace(&"c".repeat(40), &merge.sha),
            command.replace("inc-1 ", ""),
            command.split(" verified").next().unwrap().into(),
        ] {
            assert!(matches!(
                parse_command(&invalid, &merge),
                Command::Unresolved
            ));
        }
        assert!(matches!(parse_command(&command, &merge),
            Command::Valid { incident, decision: Decision::VerifiedFix(_) } if incident == "INC-1"));
    }
}
