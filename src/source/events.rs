//! Fallback feed events, synthesized by diffing two snapshots. They cover
//! anything `bd history` could not be read for (a failed call, or an old
//! issue not yet fetched), which means creates and updates with no actor.

use std::collections::{HashMap, HashSet};

use crate::model::{Actor, Change, FeedEvent, Issue};

/// Synthesizes feed events by comparing two full snapshots. Never trusts
/// `updated_at` alone for status/priority — those get their own checks so a
/// simultaneous status+priority change produces two events, not one vague
/// `Touched`. Issues in `covered` had their history read this refresh, which
/// has the actor and reason and is authoritative, so they are skipped.
pub(crate) fn diff_snapshots(
    prev: &HashMap<String, Issue>,
    next: &HashMap<String, Issue>,
    covered: &HashSet<String>,
) -> Vec<FeedEvent> {
    let mut events = Vec::new();
    for (id, issue) in next.iter().filter(|(id, _)| !covered.contains(*id)) {
        match prev.get(id) {
            None => events.push(FeedEvent {
                issue_id: id.clone(),
                timestamp: issue
                    .created_at
                    .or(issue.updated_at)
                    .unwrap_or_else(chrono::Utc::now),
                actor: issue
                    .owner
                    .clone()
                    .or_else(|| issue.created_by.clone())
                    .map(Actor),
                change: Change::Created,
                reason: None,
                derived: true,
            }),
            Some(old) => {
                let timestamp = issue.updated_at.unwrap_or_else(chrono::Utc::now);
                let derived = |change| FeedEvent {
                    issue_id: id.clone(),
                    timestamp,
                    actor: None,
                    change,
                    reason: None,
                    derived: true,
                };
                let mut has_specific_change = false;

                if old.status != issue.status {
                    has_specific_change = true;
                    events.push(derived(Change::StatusChanged {
                        old: old.status.clone(),
                        new: issue.status.clone(),
                    }));
                }
                if old.priority != issue.priority {
                    has_specific_change = true;
                    events.push(derived(Change::PriorityChanged {
                        old: old.priority,
                        new: issue.priority,
                    }));
                }
                if !has_specific_change && old.updated_at != issue.updated_at {
                    events.push(derived(Change::Touched));
                }
            }
        }
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Status;

    fn issue(id: &str, status: &str, priority: Option<i32>, updated_at: &str) -> Issue {
        let raw = serde_json::json!({
            "id": id,
            "status": status,
            "priority": priority,
            "updated_at": updated_at,
        });
        serde_json::from_value(raw).unwrap()
    }

    fn one(issue: Issue) -> HashMap<String, Issue> {
        HashMap::from([(issue.id.clone(), issue)])
    }

    #[test]
    fn differ_detects_created() {
        let next = one(issue("a-1", "open", Some(1), "2026-01-01T00:00:00Z"));
        let events = diff_snapshots(&HashMap::new(), &next, &HashSet::new());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].change, Change::Created);
        assert!(events[0].derived);
    }

    #[test]
    fn differ_detects_status_and_priority_independently() {
        let prev = one(issue("a-1", "open", Some(1), "2026-01-01T00:00:00Z"));
        let next = one(issue("a-1", "closed", Some(0), "2026-01-02T00:00:00Z"));

        let mut events = diff_snapshots(&prev, &next, &HashSet::new());
        events.sort_by_key(|e| format!("{:?}", e.change));
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0].change,
            Change::PriorityChanged {
                old: Some(1),
                new: Some(0)
            }
        );
        assert_eq!(
            events[1].change,
            Change::StatusChanged {
                old: Status::Open,
                new: Status::Closed
            }
        );
    }

    #[test]
    fn differ_falls_back_to_touched() {
        let prev = one(issue("a-1", "open", Some(1), "2026-01-01T00:00:00Z"));
        let next = one(issue("a-1", "open", Some(1), "2026-01-02T00:00:00Z"));

        let events = diff_snapshots(&prev, &next, &HashSet::new());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].change, Change::Touched);
    }

    #[test]
    fn differ_skips_issues_whose_history_was_read() {
        let prev = one(issue("a-1", "open", Some(1), "2026-01-01T00:00:00Z"));
        let next = one(issue("a-1", "closed", Some(1), "2026-01-02T00:00:00Z"));
        let covered = HashSet::from(["a-1".to_string()]);

        assert!(diff_snapshots(&prev, &next, &covered).is_empty());
        assert!(diff_snapshots(&HashMap::new(), &next, &covered).is_empty());
    }
}
