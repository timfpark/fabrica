use fabrica_core::telemetry::LogRecord;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MergedPrKey {
    Issue(String, u64),
    Pr(String, u64),
    Event(String),
}

impl MergedPrKey {
    pub(crate) fn from_event(rec: &LogRecord) -> Self {
        if let Some(issue) = rec.issue_number {
            Self::Issue(rec.repo.clone(), issue)
        } else if let Some(pr) = rec.pr_number {
            Self::Pr(rec.repo.clone(), pr)
        } else {
            Self::Event(rec.event_id.clone())
        }
    }
}

/// One analytics scope. A PR-only key is a fallback, never a reason to combine
/// distinct issue keys, regardless of which evidence arrives first.
#[derive(Default)]
pub(crate) struct MergedPrs {
    keys: BTreeSet<MergedPrKey>,
    links: BTreeSet<(MergedPrKey, MergedPrKey)>,
}

impl MergedPrs {
    pub(crate) fn record(&mut self, key: MergedPrKey, pr_number: Option<u64>) {
        if let MergedPrKey::Issue(repo, _) = &key
            && let Some(pr) = pr_number
        {
            self.links
                .insert((MergedPrKey::Pr(repo.clone(), pr), key.clone()));
        }
        self.keys.insert(key);
    }

    pub(crate) fn count(mut self) -> u64 {
        for (pr, _) in self.links {
            self.keys.remove(&pr);
        }
        self.keys.len() as u64
    }

    /// A runner record can supply the link even when only reconciled records
    /// establish that the merge was human.
    pub(crate) fn count_subset(&self, mut keys: BTreeSet<MergedPrKey>) -> u64 {
        for (pr, issue) in &self.links {
            if keys.contains(issue) {
                keys.remove(pr);
            }
        }
        // Resolve remaining PR-only evidence once, in stable issue order.
        for (pr, issue) in &self.links {
            if keys.remove(pr) {
                keys.insert(issue.clone());
            }
        }
        keys.len() as u64
    }
}
