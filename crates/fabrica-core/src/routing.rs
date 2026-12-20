use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const NEEDS_TRIAGE_LABEL: &str = "needs-triage";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Actor {
    pub login: String,
    #[serde(default)]
    pub is_bot: bool,
}

impl Actor {
    pub fn human(login: impl Into<String>) -> Self {
        Self {
            login: login.into(),
            is_bot: false,
        }
    }

    pub fn bot(login: impl Into<String>) -> Self {
        Self {
            login: login.into(),
            is_bot: true,
        }
    }

    pub fn is_human(&self, agent_logins: &[String]) -> bool {
        let login = self.login.trim();
        if login.is_empty() || self.is_bot {
            return false;
        }
        let lower = login.to_ascii_lowercase();
        if lower.ends_with("[bot]") {
            return false;
        }
        !agent_logins
            .iter()
            .any(|agent| agent.trim().eq_ignore_ascii_case(login))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineUnlabelEvent {
    pub label: String,
    pub actor: Actor,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanOwnerSource {
    IssueAuthor,
    NeedsTriageRemover,
    BacklogCreator,
    UnassignedFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanOwnerResolution {
    pub assignee: Option<String>,
    pub source: HumanOwnerSource,
}

/// Resolves the human owner per ADR 0002 Section 2:
/// 1. `issue.author` (when human, i.e., not a bot or agent account)
/// 2. Human who most recently removed `needs-triage` in the issue timeline
/// 3. Central Backlog Issue creator (when human)
/// 4. Unassigned (`None`) under its `needs-*` label
pub fn resolve_human_owner(
    issue_author: Option<&Actor>,
    timeline_unlabel_events: &[TimelineUnlabelEvent],
    backlog_creator: Option<&Actor>,
    agent_logins: &[String],
) -> HumanOwnerResolution {
    if let Some(author) = issue_author
        && author.is_human(agent_logins)
    {
        return HumanOwnerResolution {
            assignee: Some(author.login.clone()),
            source: HumanOwnerSource::IssueAuthor,
        };
    }

    let triage_remover = timeline_unlabel_events
        .iter()
        .enumerate()
        .filter(|(_, ev)| {
            ev.label.eq_ignore_ascii_case(NEEDS_TRIAGE_LABEL) && ev.actor.is_human(agent_logins)
        })
        .max_by(
            |(idx_a, a), (idx_b, b)| match (a.created_at, b.created_at) {
                (Some(ta), Some(tb)) => ta.cmp(&tb).then_with(|| idx_a.cmp(idx_b)),
                _ => idx_a.cmp(idx_b),
            },
        )
        .map(|(_, ev)| ev.actor.login.clone());

    if let Some(login) = triage_remover {
        return HumanOwnerResolution {
            assignee: Some(login),
            source: HumanOwnerSource::NeedsTriageRemover,
        };
    }

    if let Some(creator) = backlog_creator
        && creator.is_human(agent_logins)
    {
        return HumanOwnerResolution {
            assignee: Some(creator.login.clone()),
            source: HumanOwnerSource::BacklogCreator,
        };
    }

    HumanOwnerResolution {
        assignee: None,
        source: HumanOwnerSource::UnassignedFallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn prefers_human_issue_author() {
        let res = resolve_human_owner(
            Some(&Actor::human("alice")),
            &[],
            Some(&Actor::human("backlog-owner")),
            &["agent-adam".to_string()],
        );
        assert_eq!(res.assignee.as_deref(), Some("alice"));
        assert_eq!(res.source, HumanOwnerSource::IssueAuthor);
    }

    #[test]
    fn falls_back_to_most_recent_human_who_removed_needs_triage() {
        let agents = vec!["agent-adam".to_string(), "agent-betty".to_string()];
        let events = vec![
            TimelineUnlabelEvent {
                label: "needs-triage".to_string(),
                actor: Actor::human("first-triager"),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap()),
            },
            TimelineUnlabelEvent {
                label: "needs-triage".to_string(),
                actor: Actor::human("second-triager"),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 2, 10, 0, 0).unwrap()),
            },
            TimelineUnlabelEvent {
                label: "needs-triage".to_string(),
                actor: Actor::bot("dependabot[bot]"),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 3, 10, 0, 0).unwrap()),
            },
            TimelineUnlabelEvent {
                label: "needs-review".to_string(),
                actor: Actor::human("other-human"),
                created_at: Some(Utc.with_ymd_and_hms(2026, 12, 4, 10, 0, 0).unwrap()),
            },
        ];

        let res = resolve_human_owner(
            Some(&Actor::human("agent-adam")),
            &events,
            Some(&Actor::human("maintainer-carol")),
            &agents,
        );
        assert_eq!(res.assignee.as_deref(), Some("second-triager"));
        assert_eq!(res.source, HumanOwnerSource::NeedsTriageRemover);
    }

    #[test]
    fn falls_back_to_backlog_creator_and_then_unassigned() {
        let agents = vec!["agent-adam".to_string()];
        let res = resolve_human_owner(
            Some(&Actor::bot("github-actions[bot]")),
            &[],
            Some(&Actor::human("maintainer-carol")),
            &agents,
        );
        assert_eq!(res.assignee.as_deref(), Some("maintainer-carol"));
        assert_eq!(res.source, HumanOwnerSource::BacklogCreator);

        let unassigned = resolve_human_owner(
            Some(&Actor::human("agent-adam")),
            &[],
            Some(&Actor::bot("setup[bot]")),
            &agents,
        );
        assert_eq!(unassigned.assignee, None);
        assert_eq!(unassigned.source, HumanOwnerSource::UnassignedFallback);
    }
}
