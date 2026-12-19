use super::*;
use crate::runner::delivery::check_deferral;
use chrono::TimeDelta;
use fabrica_core::config::EffectiveConflictPolicy::{Off, Prefer};

const REPO: &str = "example/demo";
const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;
const POLICY: fabrica_core::config::EffectiveConflictPolicy = Prefer {
    max_deferral_age: TimeDelta::seconds(60),
};

fn candidates() -> Vec<EligibleBacklogItem> {
    [8, 3, 9, 5, 7]
        .map(|issue_number| EligibleBacklogItem {
            issue_number,
            subsystems: vec!["agent".into()],
        })
        .to_vec()
}

fn observed(age: i64) -> TriageObservation {
    TriageObservation {
        triaged_at: NOW - TimeDelta::seconds(age),
        server_date: NOW,
    }
}

#[tokio::test]
async fn deferral_reads_only_the_bypassed_prefix_and_rechecks_every_fence() {
    let github = FakeGitHub::new(FakeGitHubState {
        triage: [10, 59, 20, 0].map(|age| Ok(Some(observed(age)))).into(),
        ..Default::default()
    });
    let mut rows = candidates();
    for (policy, winner) in [(Off, 7), (POLICY, 8), (POLICY, 99)] {
        assert!(
            check_deferral(&*github, REPO, policy, &rows, winner)
                .await
                .unwrap()
                .is_none()
        );
    }
    rows.push(EligibleBacklogItem {
        issue_number: 6,
        subsystems: vec![],
    });
    assert!(
        check_deferral(&*github, REPO, POLICY, &rows, 6)
            .await
            .unwrap()
            .is_none()
    );
    rows.pop();
    assert_eq!(github.0.lock().unwrap().triage_reads, Vec::<u64>::new());
    let evidence = check_deferral(&*github, REPO, POLICY, &rows, 7)
        .await
        .unwrap()
        .unwrap();
    assert!(evidence.permits(REPO, POLICY, &rows, 7, Some(NOW)));
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, Some(NOW + TimeDelta::seconds(1))));
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, None));
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, Some(NOW - TimeDelta::seconds(1))));
    assert!(!evidence.permits(REPO, Off, &rows, 7, Some(NOW)));
    assert!(!evidence.permits(REPO, POLICY, &rows, 5, Some(NOW)));
    rows.swap(0, 1);
    assert!(!evidence.permits(REPO, POLICY, &rows, 7, Some(NOW)));
    assert_eq!(github.0.lock().unwrap().triage_reads, [8, 3, 9, 5]);
}

#[tokio::test]
async fn deferral_binds_the_whole_window_but_never_reads_past_the_skipped_rows() {
    let github = FakeGitHub::new(FakeGitHubState {
        triage: [Ok(Some(observed(59))), Ok(Some(observed(60)))].into(),
        ..Default::default()
    });
    let mut rows = candidates();
    let evidence = check_deferral(&*github, REPO, POLICY, &rows, 3)
        .await
        .unwrap()
        .unwrap();
    rows[4].issue_number = 42;
    assert!(!evidence.permits(REPO, POLICY, &rows, 3, Some(NOW)));
    assert!(
        check_deferral(&*github, REPO, POLICY, &rows, 42)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(github.0.lock().unwrap().triage_reads, [8, 8]);
}

#[tokio::test]
async fn deferral_rejects_unknown_future_and_expired_ages_including_during_collection() {
    for second in [
        None,
        Some(observed(-1)),
        Some(observed(60)),
        Some(TriageObservation {
            server_date: NOW + TimeDelta::seconds(1),
            ..observed(0)
        }),
    ] {
        let github = FakeGitHub::new(FakeGitHubState {
            triage: [Ok(Some(observed(59))), Ok(second)].into(),
            ..Default::default()
        });
        assert!(
            check_deferral(&*github, REPO, POLICY, &candidates(), 9)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(github.0.lock().unwrap().triage_reads, [8, 3]);
    }
}

#[tokio::test(start_paused = true)]
async fn deferral_stops_on_rate_pressure_or_a_shared_timeout() {
    for delay in [Duration::ZERO, Duration::from_secs(10)] {
        let github = FakeGitHub::new(FakeGitHubState {
            triage: [
                Ok(Some(observed(1))),
                Err(AgentPortError::GitHubBackoff(Duration::from_secs(60))),
            ]
            .into(),
            triage_delay: delay,
            ..Default::default()
        });
        let start = tokio::time::Instant::now();
        let error = check_deferral(&*github, REPO, POLICY, &candidates(), 7)
            .await
            .unwrap_err();
        if delay.is_zero() {
            assert!(matches!(error, AgentPortError::GitHubBackoff(_)));
            assert_eq!(start.elapsed(), Duration::from_secs(60));
        } else {
            assert!(error.to_string().contains("timed out"));
            assert_eq!(start.elapsed(), Duration::from_secs(15));
        }
        assert_eq!(github.0.lock().unwrap().triage_reads, [8, 3]);
    }
}
