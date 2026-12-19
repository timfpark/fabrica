//! Allocation is advisory until GitHub accepts the publication. Never edit a winner.
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use regex::Regex;
use std::collections::BTreeSet;

pub fn number(path: &str) -> Option<u16> {
    let file = path.strip_prefix("docs/adrs/")?.strip_suffix(".md")?;
    let (digits, _) = file.split_once('-')?;
    if file.contains('/') || digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[derive(Debug, Default, Clone)]
pub struct Allocations {
    pub merged: BTreeSet<u16>,
    pub open: Vec<(u16, u64)>,
}

#[derive(Debug)]
pub struct Repair {
    pub path: String,
    old: u16,
    new: u16,
    reason: String,
}

impl Allocations {
    pub fn next(&self, reserved: &BTreeSet<u16>) -> Result<u16, String> {
        self.next_after(0, reserved)
    }

    fn next_after(&self, previous: u16, reserved: &BTreeSet<u16>) -> Result<u16, String> {
        let last = self.merged.last().copied().unwrap_or(0).max(previous);
        (last.saturating_add(1)..=9999)
            .find(|n| !reserved.contains(n) && !self.open.iter().any(|(used, _)| used == n))
            .ok_or_else(|| "No four-digit ADR number remains; request human review.".into())
    }

    pub fn repairs(&self, paths: &[String], current: Option<u64>) -> Result<Vec<Repair>, String> {
        let mut reserved = BTreeSet::new();
        let mut proposals = Vec::new();
        for path in paths {
            if let Some(n) = number(path) {
                if !reserved.insert(n) {
                    return Err(format!(
                        "Multiple local ADRs claim {n:04}; resolve manually."
                    ));
                }
                proposals.push((n, path));
            }
        }
        proposals.sort_unstable();
        let mut repairs = Vec::new();
        for (old, path) in proposals {
            let reason = if self.merged.contains(&old) {
                "the default branch".to_owned()
            } else if let Some(pr) = self
                .open
                .iter()
                .filter(|(n, pr)| *n == old && current.is_none_or(|id| *pr < id))
                .map(|(_, pr)| pr)
                .min()
            {
                format!("PR #{pr}")
            } else {
                continue;
            };
            let new = self.next_after(old, &reserved)?;
            reserved.insert(new);
            repairs.push(Repair {
                path: path.clone(),
                old,
                new,
                reason,
            });
        }
        Ok(repairs)
    }
}

impl Repair {
    pub fn instruction(&self) -> String {
        format!(
            "ADR {:04} belongs to {}; renumber the proposal to {:04} with its links and PR metadata per .github/instructions/adr-authoring.md.",
            self.old, self.reason, self.new
        )
    }

    pub fn verify(
        &self,
        paths: &[String],
        title: &str,
        body: &str,
        diff: &str,
    ) -> Result<(), String> {
        let filename = self.path.trim_start_matches("docs/adrs/");
        let old = format!("{:04}", self.old);
        let replacement = self.path.replacen(&old, &format!("{:04}", self.new), 1);
        if !paths.contains(&replacement) {
            return Err(self.instruction());
        }
        let reference = Regex::new(&format!(r"(?i)\bADR[\s#:-]*{old}\b"))
            .expect("numeric ADR reference pattern");
        // Check only the proposal side. Never rewrite a historical mention or removed line.
        let added = diff.lines().filter_map(|line| line.strip_prefix('+'));
        for text in [title, body].into_iter().chain(added) {
            if !text.contains(&old) {
                continue;
            }
            let mut historical_link = false;
            if text.contains(filename)
                || Parser::new(text).any(|event| match event {
                    Event::Start(Tag::Link { dest_url, .. }) => {
                        let path = dest_url
                            .split_once(['?', '#'])
                            .map_or(dest_url.as_ref(), |(path, _)| path);
                        historical_link = path.rsplit('/').next().is_some_and(|name| {
                            number(&format!("docs/adrs/{name}")) == Some(self.old)
                        });
                        false
                    }
                    Event::End(TagEnd::Link) => {
                        historical_link = false;
                        false
                    }
                    Event::Text(s) | Event::Code(s) => !historical_link && reference.is_match(&s),
                    _ => false,
                })
            {
                return Err(format!(
                    "Ambiguous or stale ADR {:04} reference in new lines or PR metadata. Qualify historical links and correct the proposal before publishing.",
                    self.old
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_proposals_keep_the_lower_pr_then_yield_to_main() {
        let mut live = Allocations::default();
        live.merged.insert(36);
        live.open.extend([(37, 18), (37, 12), (38, 22)]);
        let local = vec!["docs/adrs/0037-workflows.md".to_owned()];
        assert!(live.repairs(&local, Some(12)).unwrap().is_empty());
        for pr in [Some(18), None] {
            let plan = live.repairs(&local, pr).unwrap();
            assert_eq!(plan[0].new, 39);
            assert!(plan[0].reason.contains("#12"));
        }
        live.merged.insert(37);
        let plan = live.repairs(&local, Some(12)).unwrap();
        assert_eq!(plan[0].new, 39);
        assert!(plan[0].reason.contains("default branch"));
        live.open.push((39, 12));
        assert!(
            live.repairs(&["docs/adrs/0039-workflows.md".into()], Some(12))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn distinct_replacements_skip_other_local_decisions_and_never_wrap() {
        let mut live = Allocations::default();
        live.merged.extend([1, 2]);
        let local = [1, 2, 3].map(|n| format!("docs/adrs/{n:04}-local.md"));
        let plan = live.repairs(&local, None).unwrap();
        assert_eq!(plan.iter().map(|r| r.new).collect::<Vec<_>>(), [4, 5]);
        live.merged.insert(9999);
        assert!(live.repairs(&local, None).is_err());
    }

    #[test]
    fn repair_checks_the_link_path_before_queries_and_fragments() {
        let repair = Repair {
            path: "docs/adrs/0037-workflows.md".into(),
            old: 37,
            new: 39,
            reason: "default branch".into(),
        };
        let paths = ["docs/adrs/0039-workflows.md".to_owned()];
        for suffix in ["#decision-summary", "?ref=docs/main#decision-summary"] {
            let history = format!("[ADR 0037](./0037-provisioning.md{suffix})");
            let stale = format!("+[ADR 0037](./0037-workflows.md{suffix})");
            assert!(repair.verify(&paths, "ADR 0039", &history, "").is_ok());
            assert!(repair.verify(&paths, "ADR 0039", "", &stale).is_err());
        }
        let ambiguous = "[ADR 0037](./README.md?ref=./0037-provisioning.md)";
        assert!(repair.verify(&paths, "ADR 0039", ambiguous, "").is_err());
    }

    #[test]
    fn repair_requires_matching_slug_and_metadata_without_rewriting_history() {
        let repair = Repair {
            path: "docs/adrs/0037-workflows.md".into(),
            old: 37,
            new: 39,
            reason: "default branch".into(),
        };
        let paths = ["docs/adrs/0039-workflows.md".to_owned()];
        let history = "Amends [ADR 0037](./0037-provisioning.md)";
        assert!(repair.verify(&[], "ADR 0039", "", "").is_err());
        assert!(repair.verify(&paths, "ADR 0037", "", "").is_err());
        assert!(repair.verify(&paths, "ADR-0037", "", "").is_err());
        assert!(
            repair
                .verify(&paths, "ADR 0039", "See ADR 0037", "")
                .is_err()
        );
        let diff = " ADR 0037 was already referenced here\n-[ADR 0037](./0037-workflows.md)\n+[ADR 0039](./0039-workflows.md)\n+Amends [ADR 0037](./0037-provisioning.md)";
        assert!(repair.verify(&paths, "ADR 0039", history, diff).is_ok());
        assert!(
            repair
                .verify(&paths, "ADR 0039", "", "+See ADR 0037")
                .is_err()
        );
        assert!(
            repair
                .verify(&paths, "ADR 0039", "", "+[ADR 0039](./0037-workflows.md)")
                .is_err()
        );
        assert!(
            repair
                .verify(&paths, "ADR 0039", "See 0037-workflows.md", "")
                .is_err()
        );
    }
}
