//! ADR 0023 delivery checkpoints. Only the key identifies work; queue metadata is diagnostic.

use super::{
    CANONICAL_MARKER_VERSION, KnownMarkerKind, MarkerFormatError, MarkerRejection,
    MarkerRejectionReason, MarkerSurface, MarkerVerificationContext, ParsedMarker,
    TrustedActorPolicy, VerifiedTraceAnchor, check_marker_field, compute_issue_trace_id,
    extract_markers, format_kv_marker, is_valid_sha40, parse_positive_u64, rejection_for,
    verify_tier1_actor,
};
use crate::agent::AgentPullRequest;
use crate::attempt::{CommentMarkerRejection, PrConversationComment};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeliveryOperation {
    Update,
    AutoMerge,
    MergeQueue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeliveryPhase {
    Intent,
    Accepted,
    Retired,
    Followup,
    Done,
}

impl DeliveryPhase {
    pub const fn terminal(self) -> bool {
        matches!(self, Self::Retired | Self::Done)
    }

    pub const fn can_follow(self, previous: Option<Self>, operation: DeliveryOperation) -> bool {
        match self {
            Self::Intent => previous.is_none(),
            Self::Accepted => matches!(previous, Some(Self::Intent)),
            Self::Retired => matches!(previous, Some(Self::Intent | Self::Accepted)),
            // A merge can be confirmed after losing the acceptance response.
            Self::Followup => {
                !matches!(operation, DeliveryOperation::Update)
                    && matches!(previous, Some(Self::Intent | Self::Accepted))
            }
            Self::Done => matches!(previous, Some(Self::Followup)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeliveryTarget {
    pub repo: String,
    pub pr: u64,
    pub issue: u64,
    pub head_sha: String,
    pub target_sha: String,
    pub operation: DeliveryOperation,
}

impl DeliveryTarget {
    pub fn checkpoint(&self, phase: DeliveryPhase) -> DeliveryCheckpoint {
        DeliveryCheckpoint {
            target: self.clone(),
            phase,
            queue_entry_id: None,
            group_sha: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryCheckpoint {
    pub target: DeliveryTarget,
    pub phase: DeliveryPhase,
    pub queue_entry_id: Option<String>,
    pub group_sha: Option<String>,
}

impl DeliveryCheckpoint {
    pub fn format_comment_line(&self) -> Result<String, MarkerFormatError> {
        let t = &self.target;
        let operation = match t.operation {
            DeliveryOperation::Update => "update",
            DeliveryOperation::AutoMerge => "auto_merge",
            DeliveryOperation::MergeQueue => "merge_queue",
        };
        let phase = match self.phase {
            DeliveryPhase::Intent => "intent",
            DeliveryPhase::Accepted => "accepted",
            DeliveryPhase::Retired => "retired",
            DeliveryPhase::Followup => "followup",
            DeliveryPhase::Done => "done",
        };
        check_marker_field("pr", &t.pr.to_string(), t.pr > 0)?;
        check_marker_field("issue", &t.issue.to_string(), t.issue > 0)?;
        check_marker_field("head", &t.head_sha, is_valid_sha40(&t.head_sha))?;
        check_marker_field("target", &t.target_sha, is_valid_sha40(&t.target_sha))?;
        let key = format!(
            "delivery:{}:{}:{}:{}:{operation}:{phase}",
            t.pr, t.issue, t.head_sha, t.target_sha
        );
        let mut fields = vec![("key", key.as_str())];
        if let Some(id) = &self.queue_entry_id {
            fields.push(("queue_entry_id", id));
        }
        if let Some(sha) = &self.group_sha {
            check_marker_field("group_sha", sha, is_valid_sha40(sha))?;
            fields.push(("group_sha", sha));
        }
        format_kv_marker("idempotency", CANONICAL_MARKER_VERSION, &fields)
    }
}

fn parse(marker: &ParsedMarker, repo: &str) -> Option<DeliveryCheckpoint> {
    let mut parts = marker.field("key")?.strip_prefix("delivery:")?.split(':');
    let pr = parse_positive_u64(parts.next()?)?;
    let issue = parse_positive_u64(parts.next()?)?;
    let head = parts.next()?;
    let target = parts.next()?;
    let operation = match parts.next()? {
        "update" => DeliveryOperation::Update,
        "auto_merge" => DeliveryOperation::AutoMerge,
        "merge_queue" => DeliveryOperation::MergeQueue,
        _ => return None,
    };
    let phase = match parts.next()? {
        "intent" => DeliveryPhase::Intent,
        "accepted" => DeliveryPhase::Accepted,
        "retired" => DeliveryPhase::Retired,
        "followup" => DeliveryPhase::Followup,
        "done" => DeliveryPhase::Done,
        _ => return None,
    };
    if parts.next().is_some()
        || !is_valid_sha40(head)
        || !is_valid_sha40(target)
        || marker
            .field("group_sha")
            .is_some_and(|s| !is_valid_sha40(s))
    {
        return None;
    }
    Some(DeliveryCheckpoint {
        target: DeliveryTarget {
            repo: repo.into(),
            pr,
            issue,
            head_sha: head.into(),
            target_sha: target.into(),
            operation,
        },
        phase,
        queue_entry_id: marker.field("queue_entry_id").map(str::to_owned),
        group_sha: marker.field("group_sha").map(str::to_owned),
    })
}

pub(super) fn verify(
    body: &str,
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
) -> Result<DeliveryCheckpoint, MarkerRejection> {
    verify_identity(body, marker, ctx, ctx.delivery.map(|(_, trace)| trace))
}

fn verify_identity(
    body: &str,
    marker: &ParsedMarker,
    ctx: &MarkerVerificationContext<'_>,
    trace: Option<&VerifiedTraceAnchor>,
) -> Result<DeliveryCheckpoint, MarkerRejection> {
    let reject = |reason, message| rejection_for(marker, reason, message);
    if marker.surface != MarkerSurface::PrComment {
        return Err(reject(
            MarkerRejectionReason::InvalidSurface,
            "delivery requires a PR conversation comment",
        ));
    }
    if marker.span.start != 0 || marker.span.end != body.len() {
        return Err(reject(
            MarkerRejectionReason::MalformedSyntax,
            "delivery requires one standalone checkpoint",
        ));
    }
    if !ctx
        .pr_author
        .is_some_and(|a| a.eq_ignore_ascii_case(&ctx.actor.login))
    {
        return Err(reject(
            MarkerRejectionReason::UntrustedAuthor,
            "delivery requires the PR author",
        ));
    }
    let mismatch = || {
        reject(
            MarkerRejectionReason::ScopeMismatch,
            "delivery requires a matching repository, PR and verified issue trace",
        )
    };
    let trace = trace.ok_or_else(mismatch)?;
    let repo = ctx.repo.ok_or_else(mismatch)?;
    let checkpoint = parse(marker, repo).ok_or_else(|| {
        reject(
            MarkerRejectionReason::MalformedSyntax,
            "invalid delivery checkpoint",
        )
    })?;
    if repo.is_empty()
        || ctx
            .delivery
            .is_some_and(|(expected, _)| expected.repo != repo)
        || ctx.entity_number != Some(checkpoint.target.pr)
        || checkpoint.target.issue != trace.issue
        || trace.trace_id != compute_issue_trace_id(repo, trace.issue)
    {
        return Err(mismatch());
    }
    Ok(checkpoint)
}

pub(super) fn verify_scope(
    marker: &ParsedMarker,
    checkpoint: &DeliveryCheckpoint,
    ctx: &MarkerVerificationContext<'_>,
) -> Result<(), MarkerRejection> {
    if ctx
        .delivery
        .is_some_and(|(target, _)| *target == checkpoint.target)
        && ctx.pr_head_sha == Some(checkpoint.target.head_sha.as_str())
    {
        Ok(())
    } else {
        Err(rejection_for(
            marker,
            MarkerRejectionReason::ScopeMismatch,
            "delivery operation or SHA lineage mismatch",
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryRecord {
    pub intent_at: DateTime<Utc>,
    pub comment_id: u64,
    pub checkpoint: DeliveryCheckpoint,
}

#[derive(Debug, Default)]
pub struct DeliveryEvaluation {
    pub record: Option<DeliveryRecord>,
    pub conflict: bool,
    pub rejections: Vec<CommentMarkerRejection>,
}

/// Fold only server-ordered, author-owned checkpoints. A different outstanding operation
/// cannot authorize work, but must not disappear on a policy change or lost index.
pub fn evaluate_delivery(
    repo: &str,
    pr: &AgentPullRequest,
    trace: Option<&VerifiedTraceAnchor>,
    expected: &DeliveryTarget,
    comments: &[PrConversationComment],
    policy: &TrustedActorPolicy,
) -> DeliveryEvaluation {
    history(repo, pr, trace, Some(expected), comments, policy)
}

/// Discover an outstanding author checkpoint without assuming the current policy
/// or head was the one submitted. The caller must independently check both SHAs.
pub fn discover_delivery(
    repo: &str,
    pr: &AgentPullRequest,
    trace: Option<&VerifiedTraceAnchor>,
    comments: &[PrConversationComment],
    policy: &TrustedActorPolicy,
) -> DeliveryEvaluation {
    history(repo, pr, trace, None, comments, policy)
}

fn history(
    repo: &str,
    pr: &AgentPullRequest,
    trace: Option<&VerifiedTraceAnchor>,
    expected: Option<&DeliveryTarget>,
    comments: &[PrConversationComment],
    policy: &TrustedActorPolicy,
) -> DeliveryEvaluation {
    let mut result = DeliveryEvaluation::default();
    let mut ordered = Vec::new();
    for comment in comments {
        let actor = comment.to_marker_actor();
        // History is pinned to the independently verified operation head. The runner
        // checks the live head separately before advancing or repairing the index.
        let mut ctx = MarkerVerificationContext::for_pr_comment(
            &actor,
            pr.author.as_deref().unwrap_or_default(),
            expected.map_or(&pr.head_sha, |t| &t.head_sha),
        )
        .with_repo(repo)
        .with_entity_number(pr.number);
        if let (Some(target), Some(trace)) = (expected, trace) {
            ctx = ctx.with_delivery(target, trace);
        }
        let mut reject = |rejection| {
            result.rejections.push(CommentMarkerRejection {
                comment_id: comment.id.clone(),
                actor_login: actor.login.clone(),
                rejection,
            });
        };
        let extracted = extract_markers(&comment.body, MarkerSurface::PrComment);
        for rejection in extracted.rejections {
            if rejection.marker_kind == "idempotency" {
                reject(rejection);
            }
        }
        for marker in extracted.markers {
            if marker.known_kind != KnownMarkerKind::Idempotency
                || !marker
                    .field("key")
                    .is_some_and(|key| key == "delivery" || key.starts_with("delivery:"))
            {
                continue;
            }
            let checkpoint = match verify_tier1_actor(&marker, &actor, policy)
                .and_then(|()| verify_identity(&comment.body, &marker, &ctx, trace))
            {
                Ok(checkpoint) => checkpoint,
                Err(reason) => {
                    reject(reason);
                    continue;
                }
            };
            let Some(id) = parse_positive_u64(&comment.id) else {
                reject(rejection_for(
                    &marker,
                    MarkerRejectionReason::MalformedSyntax,
                    "missing GitHub delivery comment ID",
                ));
                result.conflict = true;
                continue;
            };
            if expected.is_some()
                && let Err(reason) = verify_scope(&marker, &checkpoint, &ctx)
            {
                reject(reason);
            }
            ordered.push((comment.created_at, id, checkpoint, marker));
        }
    }
    ordered.sort_by_key(|(time, id, ..)| (*time, *id));
    fold_history(&ordered, pr, expected, &mut result);
    result
}

fn fold_history(
    ordered: &[(DateTime<Utc>, u64, DeliveryCheckpoint, ParsedMarker)],
    pr: &AgentPullRequest,
    expected: Option<&DeliveryTarget>,
    result: &mut DeliveryEvaluation,
) {
    let mut ids = BTreeMap::new();
    let mut keys = BTreeSet::new();
    let mut records: BTreeMap<&DeliveryTarget, DeliveryRecord> = BTreeMap::new();
    for (created_at, comment_id, checkpoint, marker) in ordered {
        let target = &checkpoint.target;
        let key = (target, checkpoint.phase);
        let identity = (created_at, key);
        let conflicting_id = ids
            .insert(comment_id, identity)
            .is_some_and(|old| old != identity);
        if !conflicting_id && !keys.insert(key) {
            continue;
        }
        let prior = records.get(target);
        let phase = prior.map(|r| r.checkpoint.phase);
        if !conflicting_id && checkpoint.phase.can_follow(phase, target.operation) {
            let intent_at = prior.map_or(*created_at, |r| r.intent_at);
            records.insert(
                target,
                DeliveryRecord {
                    intent_at,
                    comment_id: *comment_id,
                    checkpoint: checkpoint.clone(),
                },
            );
        } else {
            result.conflict = true;
            result.rejections.push(CommentMarkerRejection {
                comment_id: comment_id.to_string(),
                actor_login: pr.author.clone().unwrap_or_default(),
                rejection: rejection_for(
                    marker,
                    MarkerRejectionReason::ScopeMismatch,
                    "inconsistent delivery history",
                ),
            });
        }
    }
    let Some(expected) = expected.or_else(|| {
        records
            .keys()
            .copied()
            .find(|key| records[key].checkpoint.phase != DeliveryPhase::Retired)
    }) else {
        return;
    };
    let current = records.remove(expected);
    // A no-op update can retire without changing the head. Only merge requests
    // consume that head for re-entry; the exact update key remains deduplicated.
    result.conflict |= records.values().any(|r| {
        r.checkpoint.phase != DeliveryPhase::Retired
            || (r.checkpoint.target.head_sha == expected.head_sha
                && r.checkpoint.target.operation != DeliveryOperation::Update
                && expected.operation != DeliveryOperation::Update)
    });
    if !result.conflict {
        result.record = current;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marker::*;

    fn target() -> DeliveryTarget {
        DeliveryTarget {
            repo: "acme/demo".into(),
            pr: 23,
            issue: 17,
            head_sha: "a".repeat(40),
            target_sha: "b".repeat(40),
            operation: DeliveryOperation::MergeQueue,
        }
    }

    #[test]
    fn delivery_keys_round_trip_and_reject_noncanonical_tokens() {
        let mut expected = target();
        for op in [
            DeliveryOperation::Update,
            DeliveryOperation::AutoMerge,
            DeliveryOperation::MergeQueue,
        ] {
            expected.operation = op;
            for phase in [
                DeliveryPhase::Intent,
                DeliveryPhase::Accepted,
                DeliveryPhase::Retired,
                DeliveryPhase::Followup,
                DeliveryPhase::Done,
            ] {
                let mut checkpoint = expected.checkpoint(phase);
                if op == DeliveryOperation::MergeQueue {
                    checkpoint.queue_entry_id = Some("Q_123".into());
                    checkpoint.group_sha = Some("c".repeat(40));
                }
                let body = checkpoint.format_comment_line().unwrap();
                let extracted = extract_markers(&body, MarkerSurface::PrComment);
                assert_eq!(
                    parse(&extracted.markers[0], &expected.repo),
                    Some(checkpoint)
                );
            }
        }
        let mut intent = expected.checkpoint(DeliveryPhase::Intent);
        let body = intent.format_comment_line().unwrap();
        for (from, to) in [
            (":23:", ":0:"),
            (":17:", ":017:"),
            (":23:", ":x:"),
            ("aaaa", "aaa"),
            ("bbbb", "bbbg"),
            ("merge_queue", "merge"),
            ("intent", "other"),
            ("intent", "intent:extra"),
        ] {
            let extracted = extract_markers(&body.replace(from, to), MarkerSurface::PrComment);
            assert_eq!(parse(&extracted.markers[0], &expected.repo), None);
        }
        intent.queue_entry_id = Some("q".repeat(MAX_MARKER_LINE_BYTES));
        assert!(matches!(
            intent.format_comment_line(),
            Err(MarkerFormatError::LineTooLong { .. })
        ));
        intent.queue_entry_id = None;
        intent.target.target_sha.truncate(39);
        assert!(intent.format_comment_line().is_err());
    }

    #[test]
    fn delivery_requires_standalone_author_comment_and_independent_scope() {
        let expected = target();
        let actor = MarkerActor::new("agent[bot]");
        let policy = TrustedActorPolicy::new("agent[bot]", ["sibling[bot]"]);
        let trace = verify_trace_anchor(
            &format!("Closes #17\n<!-- fabrica:trace v=1 issue=17 trace_id={} claimed_at=2026-01-01T00:00:00Z -->", compute_issue_trace_id(&expected.repo, 17)),
            &TraceVerificationContext { repo: &expected.repo, backlog_issue: None, closing_issues: None, is_fork: false, pr_author: &actor },
            &policy,
        ).anchor.unwrap();
        let body = expected
            .checkpoint(DeliveryPhase::Intent)
            .format_comment_line()
            .unwrap();
        let key = format!(
            "delivery:23:17:{}:{}:merge_queue:intent",
            expected.head_sha, expected.target_sha
        );
        let ctx =
            MarkerVerificationContext::for_pr_comment(&actor, &actor.login, &expected.head_sha)
                .with_repo(&expected.repo)
                .with_entity_number(23)
                .with_expected_idempotency_key(&key)
                .with_expected_idempotency_target(IdempotencyTarget::new(
                    MarkerSurface::PrComment,
                    23,
                ));
        let check = |body: &str, surface, ctx: &MarkerVerificationContext<'_>| {
            extract_verified_markers(body, surface, ctx, &policy)
        };
        assert_eq!(check(&body, MarkerSurface::PrComment, &ctx).markers, []);
        let ctx = ctx.with_delivery(&expected, &trace);
        assert_eq!(
            check(&body, MarkerSurface::PrComment, &ctx).markers.len(),
            1
        );
        for sample in [
            format!("> {body}"),
            format!("    {body}"),
            format!("~~~\n{body}\n~~~"),
            format!("<!--\n{body}\n-->"),
            format!("{body}\n{body}"),
            format!("prose\n{body}"),
        ] {
            assert_eq!(check(&sample, MarkerSurface::PrComment, &ctx).markers, []);
        }
        let wrong_surface = ctx
            .clone()
            .with_expected_idempotency_target(IdempotencyTarget::new(
                MarkerSurface::IssueComment,
                23,
            ));
        assert_eq!(
            check(&body, MarkerSurface::IssueComment, &wrong_surface).markers,
            []
        );
        let sibling = MarkerActor::new("sibling[bot]");
        let human = MarkerActor::new("operator")
            .with_user_type(ActorUserType::User)
            .with_collaborator_permission(CollaboratorPermission::Write);
        for wrong in [
            ctx.clone().with_repo("acme/other"),
            ctx.clone().with_entity_number(22),
            ctx.clone().with_pr_head_sha(&expected.target_sha),
            MarkerVerificationContext {
                actor: &sibling,
                ..ctx.clone()
            },
            MarkerVerificationContext {
                actor: &human,
                ..ctx.clone()
            },
        ] {
            let result = check(&body, MarkerSurface::PrComment, &wrong);
            assert_eq!(result.markers, []);
            assert_eq!(result.rejections.len(), 1);
        }
        for changed in [
            key.replace(":17:", ":18:"),
            key.replace("merge_queue", "update"),
            key.replace("bbbb", "cccc"),
            key.replace("aaaa", "dddd"),
        ] {
            let wrong = ctx.clone().with_expected_idempotency_key(&changed);
            let result = check(
                &body.replace(&key, &changed),
                MarkerSurface::PrComment,
                &wrong,
            );
            assert_eq!(result.markers, []);
        }
    }
}
