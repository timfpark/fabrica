//! Compact, clock-specific evidence for ADR 0032 active throughput.
use crate::telemetry::{DEFAULT_WORKFLOW, LogRecord, event_fields, events};
use crate::telemetry_api::{
    Interval, StoredGitHubTimelineEvent, extract_stage_completed_interval, merge_intervals,
    sum_intervals_ms,
};
use crate::topology::is_active_command_source;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::BTreeMap;

pub fn snapshot_pr(event: &StoredGitHubTimelineEvent) -> Option<u64> {
    event.pr_number.filter(|pr| {
        event.event_type == "merged" && event.github_event_id == format!("snapshot:pr:{pr}:merged")
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct ActiveScope {
    pub repo: Option<String>,
    pub agent: Option<String>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Completion {
    pub repo: String,
    pub pr_number: u64,
    pub issue_number: Option<u64>,
    pub owner: Option<String>,
    pub merged_at: Option<DateTime<Utc>>,
    pub actor: Option<String>,
    pub sha: Option<String>,
    pub untracked: bool,
    /// Runner completion for this exact repository, PR and GitHub merge SHA.
    pub runner: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Merger {
    Autonomous,
    Human,
    Unknown,
}

impl Completion {
    pub fn merger(&self) -> Merger {
        let Some(actor) = self
            .actor
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Merger::Unknown;
        };
        if !crate::backlog::is_valid_github_login(actor)
            || actor.eq_ignore_ascii_case("ghost")
            || actor.eq_ignore_ascii_case("unknown")
        {
            return Merger::Unknown;
        }
        if self
            .runner
            .as_ref()
            .is_some_and(|r| actor.eq_ignore_ascii_case(r))
            || actor.eq_ignore_ascii_case("github-merge-queue[bot]")
            || (crate::diagnostics::is_bot_login(actor)
                && self
                    .owner
                    .as_ref()
                    .is_some_and(|o| actor.eq_ignore_ascii_case(o)))
        {
            Merger::Autonomous
        } else if crate::diagnostics::is_bot_login(actor)
            || self
                .owner
                .as_ref()
                .is_some_and(|o| actor.eq_ignore_ascii_case(o))
        {
            Merger::Unknown
        } else {
            Merger::Human
        }
    }
}

/// Missing boundaries are point diagnostics, never inferred active time.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Execution {
    pub repo: String,
    pub agent: String,
    pub issue_number: Option<u64>,
    pub pr_number: Option<u64>,
    pub reviewer: bool,
    pub start_ms: Option<i64>,
    pub end_ms: i64,
}

impl Execution {
    pub fn project(event: &LogRecord) -> Option<Self> {
        if event.workflow.as_str() != DEFAULT_WORKFLOW || event.repo.trim().is_empty() {
            return None;
        }
        let stage = event.stage.as_ref().map(crate::stage::StageId::as_str);
        if !matches!(
            stage,
            None | Some(
                "readiness"
                    | "implementation"
                    | "review"
                    | "feedback"
                    | "ci_fix"
                    | "conflict_resolution"
                    | "merge"
                    | "visual_review"
                    | "local_check_retry"
            )
        ) {
            return None;
        }
        let mut end_ms = event.ts.timestamp_millis();
        let duration = event
            .fields
            .get(event_fields::DURATION_MS)
            .and_then(serde_json::Value::as_u64);
        let start_ms = match event.event.as_str() {
            events::COPILOT_INVOKED => None,
            events::COMMAND_COMPLETED
                if !event
                    .fields
                    .get(event_fields::SOURCE)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(is_active_command_source) =>
            {
                return None;
            }
            events::COPILOT_COMPLETED | events::COMMAND_COMPLETED => duration
                .and_then(|d| i64::try_from(d).ok())
                .and_then(|d| end_ms.checked_sub(d))
                .filter(|s| DateTime::from_timestamp_millis(*s).is_some()),
            events::STAGE_COMPLETED => {
                if matches!(
                    event
                        .fields
                        .get(event_fields::PHASE)
                        .and_then(serde_json::Value::as_str),
                    Some("poll" | "polling" | "ci_wait" | "queue" | "human_wait")
                ) {
                    return None;
                }
                extract_stage_completed_interval(event)
                    .and_then(|iv| {
                        DateTime::from_timestamp_millis(iv.start_ms)?;
                        end_ms = iv.end_ms;
                        Some(iv.start_ms)
                    })
                    .or_else(|| (duration == Some(0)).then_some(end_ms))
            }
            _ => return None,
        };
        Some(Self {
            repo: event.repo.clone(),
            agent: event.agent.trim().to_ascii_lowercase(),
            issue_number: event.issue_number,
            pr_number: event.pr_number,
            reviewer: matches!(stage, Some("review" | "visual_review")),
            start_ms: start_ms.filter(|_| !event.agent.trim().is_empty()),
            end_ms,
        })
    }

    #[must_use]
    pub fn before_merge(mut self, terminal: Option<DateTime<Utc>>) -> Self {
        if let Some(at) = terminal.map(|t| t.timestamp_millis())
            && self.end_ms >= at
        {
            // A missing interval reported after completion isn't a pre-merge gap.
            self.start_ms.get_or_insert(self.end_ms);
            self.end_ms = at;
        }
        self
    }

    pub fn clipped(&self, from: i64, to: i64) -> Option<Self> {
        let mut sample = self.clone();
        if let Some(start) = self.start_ms {
            let iv = Interval::new(start, self.end_ms)?.clamp(from, to)?;
            sample.start_ms = Some(iv.start_ms);
            sample.end_ms = iv.end_ms;
        } else if !(from..to).contains(&self.end_ms) {
            return None;
        }
        Some(sample)
    }
}

#[derive(Default, Debug, Serialize)]
pub struct ActiveEvidence {
    pub merges: Vec<Completion>,
    pub activity: Vec<Execution>,
}

#[derive(Default)]
pub struct Effort {
    pub agents: usize,
    pub active_ms: u64,
    pub author_ms: u64,
    pub reviewer_ms: u64,
    pub missing: usize,
}

impl ActiveEvidence {
    pub fn effort(&self, from: i64, to: i64) -> Effort {
        let mut agents = BTreeMap::new();
        let mut result = Effort::default();
        for e in &self.activity {
            let Some(start) = e.start_ms else {
                result.missing += usize::from((from..to).contains(&e.end_ms));
                continue;
            };
            if let Some(iv) = Interval::new(start, e.end_ms).and_then(|i| i.clamp(from, to)) {
                let spans = agents
                    .entry(&e.agent)
                    .or_insert_with(|| [vec![], vec![], vec![]]);
                spans[0].push(iv);
                spans[1 + usize::from(e.reviewer)].push(iv);
            }
        }
        result.agents = agents.len();
        let union = |spans| sum_intervals_ms(&merge_intervals(spans));
        for [all, author, reviewer] in agents.into_values() {
            result.active_ms += union(all);
            result.author_ms += union(author);
            result.reviewer_ms += union(reviewer);
        }
        result
    }
}
