//! The audit trail, read from `bd history <id> --events`. Unlike the
//! `interactions.jsonl` sidecar this table is always recorded, so it needs
//! no `audit.enabled` setting. `bd` offers it per issue only, so
//! [`HistoryFeed`] fetches just the issues whose `updated_at` moved.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::bd::BdClient;
use crate::model::{Actor, Change, FeedEvent, Issue, Status};

/// On first load only the most recently touched issues are read; older ones
/// are fetched when they change. Each `bd` call costs ~0.5s.
const INITIAL_ISSUES: usize = 30;
const CONCURRENCY: usize = 6;
/// Cap on the free-text detail of a history entry shown in the feed.
const NOTE_MAX: usize = 120;

/// One row of `bd history <id> --events --json`. `old_value`/`new_value` are
/// strings holding either JSON (a full issue snapshot before, the changed
/// fields after) or plain text, depending on `event_type`.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct HistoryRow {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) issue_id: String,
    pub(crate) event_type: String,
    #[serde(default)]
    pub(crate) actor: Option<String>,
    #[serde(default)]
    pub(crate) old_value: Option<String>,
    #[serde(default)]
    pub(crate) new_value: Option<String>,
    pub(crate) created_at: DateTime<Utc>,
}

fn json_object(raw: &Option<String>) -> Map<String, Value> {
    match raw.as_deref().map(serde_json::from_str::<Value>) {
        Some(Ok(Value::Object(map))) => map,
        _ => Map::new(),
    }
}

fn display(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn status_of(map: &Map<String, Value>) -> Option<Status> {
    map.get("status").and_then(Value::as_str).map(Status::parse)
}

fn status_change(before: Option<Status>, after: Status, tracked: &mut Status) -> Change {
    let old = before.unwrap_or_else(|| tracked.clone());
    *tracked = after.clone();
    Change::StatusChanged { old, new: after }
}

/// A history entry with no dedicated `Change`: label and, when it adds
/// something, its text (`label added`, `dependency added: … blocks …`).
fn note(event_type: &str, new_value: &Option<String>) -> Change {
    let label = event_type.replace('_', " ");
    let detail = new_value
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty() && *d != "null" && !d.starts_with('{'));
    let Some(detail) = detail else {
        return Change::Note(label);
    };
    let detail: String = detail.chars().take(NOTE_MAX).collect();
    let first_word = label.split(' ').next().unwrap_or_default();
    if detail.to_lowercase().contains(first_word) {
        Change::Note(detail)
    } else {
        Change::Note(format!("{label}: {detail}"))
    }
}

/// Maps one issue's history (newest first, as `bd` prints it) onto feed
/// events. Each is paired with a stable key (`<row id>#<n>`, as one row can
/// yield several events) so repeated reads can be de-duplicated.
pub(crate) fn to_feed_events(rows_newest_first: &[HistoryRow]) -> Vec<(String, FeedEvent)> {
    let mut out = Vec::new();
    // Replayed oldest first so `closed`/`reopened` rows, which carry no
    // status of their own, know what they changed from.
    let mut tracked = Status::Open;
    for row in rows_newest_first.iter().rev() {
        let old = json_object(&row.old_value);
        let new = json_object(&row.new_value);
        let mut changes: Vec<(Change, Option<String>)> = Vec::new();

        match row.event_type.as_str() {
            "created" => changes.push((Change::Created, None)),
            "status_changed" | "claimed" => {
                if let Some(after) = status_of(&new) {
                    changes.push((status_change(status_of(&old), after, &mut tracked), None));
                }
            }
            "closed" => {
                let reason = row.new_value.clone().filter(|r| !r.is_empty());
                changes.push((status_change(None, Status::Closed, &mut tracked), reason));
            }
            "reopened" => changes.push((status_change(None, Status::Open, &mut tracked), None)),
            "updated" => {
                for (field, value) in &new {
                    let change = match field.as_str() {
                        "status" => match value.as_str() {
                            Some(s) => {
                                status_change(status_of(&old), Status::parse(s), &mut tracked)
                            }
                            None => continue,
                        },
                        "priority" => Change::PriorityChanged {
                            old: old
                                .get("priority")
                                .and_then(Value::as_i64)
                                .map(|p| p as i32),
                            new: value.as_i64().map(|p| p as i32),
                        },
                        _ => Change::FieldChanged {
                            field: field.clone(),
                            old: old.get(field).and_then(display),
                            new: display(value),
                        },
                    };
                    changes.push((change, None));
                }
            }
            other => changes.push((note(other, &row.new_value), None)),
        }

        for (n, (change, reason)) in changes.into_iter().enumerate() {
            out.push((
                format!("{}#{n}", row.id),
                FeedEvent {
                    issue_id: row.issue_id.clone(),
                    timestamp: row.created_at,
                    actor: row.actor.clone().filter(|a| !a.is_empty()).map(Actor),
                    change,
                    reason,
                    derived: false,
                },
            ));
        }
    }
    out
}

#[derive(Default)]
pub(crate) struct HistoryBatch {
    /// Events not delivered by an earlier refresh, unordered.
    pub(crate) events: Vec<FeedEvent>,
    /// Issues whose history was read successfully this refresh; the snapshot
    /// differ stays quiet about them.
    pub(crate) covered: HashSet<String>,
    pub(crate) failures: usize,
}

/// Remembers what has been read so each refresh only asks `bd` about issues
/// that changed.
#[derive(Default)]
pub(crate) struct HistoryFeed {
    synced: HashMap<String, Option<DateTime<Utc>>>,
    seen: HashSet<String>,
    started: bool,
}

impl HistoryFeed {
    pub(crate) async fn refresh(&mut self, client: &BdClient, issues: &[Issue]) -> HistoryBatch {
        let live: HashSet<&str> = issues.iter().map(|i| i.id.as_str()).collect();
        self.synced.retain(|id, _| live.contains(id.as_str()));

        let mut stale: Vec<&Issue> = issues
            .iter()
            .filter(|i| self.synced.get(&i.id) != Some(&i.updated_at))
            .collect();
        if !self.started {
            self.started = true;
            stale.sort_by_key(|i| std::cmp::Reverse(i.updated_at));
            for older in stale.split_off(stale.len().min(INITIAL_ISSUES)) {
                self.synced.insert(older.id.clone(), older.updated_at);
            }
        }

        let permits = Arc::new(Semaphore::new(CONCURRENCY));
        let mut tasks = JoinSet::new();
        for issue in stale {
            let (client, permits) = (client.clone(), permits.clone());
            let (id, updated_at) = (issue.id.clone(), issue.updated_at);
            tasks.spawn(async move {
                let _permit = permits.acquire().await;
                let rows = client.history(&id).await;
                (id, updated_at, rows)
            });
        }

        let mut batch = HistoryBatch::default();
        while let Some(joined) = tasks.join_next().await {
            let Ok((id, updated_at, rows)) = joined else {
                batch.failures += 1;
                continue;
            };
            match rows {
                // Not recorded on failure, so the next refresh retries it.
                Err(_) => batch.failures += 1,
                Ok(rows) => {
                    self.synced.insert(id.clone(), updated_at);
                    batch.covered.insert(id);
                    for (key, event) in to_feed_events(&rows) {
                        if self.seen.insert(key) {
                            batch.events.push(event);
                        }
                    }
                }
            }
        }
        batch
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(json: serde_json::Value) -> Vec<HistoryRow> {
        serde_json::from_value(json).unwrap()
    }

    /// Shape captured from `bd history <id> --events --json` (bd 1.3.4),
    /// newest first: create, claim-style status change, priority bump, close.
    fn sample() -> Vec<HistoryRow> {
        rows(serde_json::json!([
            {"id":"r4","issue_id":"a-1","event_type":"closed","actor":"x","old_value":"","new_value":"done","created_at":"2026-12-14T00:58:40Z"},
            {"id":"r3","issue_id":"a-1","event_type":"updated","actor":"y",
             "old_value":"{\"id\":\"a-1\",\"status\":\"in_progress\",\"priority\":2}",
             "new_value":"{\"priority\":1}","created_at":"2026-12-14T00:58:40Z"},
            {"id":"r2","issue_id":"a-1","event_type":"status_changed","actor":"x",
             "old_value":"{\"id\":\"a-1\",\"status\":\"open\",\"priority\":2}",
             "new_value":"{\"status\":\"in_progress\"}","created_at":"2026-12-14T00:58:39Z"},
            {"id":"r1","issue_id":"a-1","event_type":"created","actor":"Rohit Gudi","old_value":"","new_value":"","created_at":"2026-12-14T00:58:39Z"}
        ]))
    }

    #[test]
    fn replays_history_oldest_first_into_typed_changes() {
        let events = to_feed_events(&sample());
        let changes: Vec<_> = events.iter().map(|(_, e)| e.change.clone()).collect();
        assert_eq!(
            changes,
            vec![
                Change::Created,
                Change::StatusChanged {
                    old: Status::Open,
                    new: Status::InProgress
                },
                Change::PriorityChanged {
                    old: Some(2),
                    new: Some(1)
                },
                // `closed` rows carry no status, so it comes from the replay.
                Change::StatusChanged {
                    old: Status::InProgress,
                    new: Status::Closed
                },
            ]
        );
        let closed = &events[3].1;
        assert_eq!(closed.reason.as_deref(), Some("done"));
        assert_eq!(closed.actor.as_ref().map(|a| a.0.as_str()), Some("x"));
        assert!(!closed.derived);
    }

    #[test]
    fn updated_row_with_several_fields_yields_one_event_per_field_with_distinct_keys() {
        let events = to_feed_events(&rows(serde_json::json!([
            {"id":"r1","issue_id":"a-1","event_type":"updated","actor":"x",
             "old_value":"{\"title\":\"old\",\"priority\":3}",
             "new_value":"{\"title\":\"new\",\"priority\":0}","created_at":"2026-12-14T00:00:00Z"}
        ])));
        assert_eq!(events.len(), 2);
        assert_ne!(events[0].0, events[1].0);
        assert!(events.iter().any(|(_, e)| matches!(&e.change,
            Change::FieldChanged { field, old, new }
                if field == "title" && old.as_deref() == Some("old") && new.as_deref() == Some("new"))));
    }

    #[test]
    fn reopen_and_unrecognised_rows_become_status_changes_and_notes() {
        let events = to_feed_events(&rows(serde_json::json!([
            {"id":"r3","issue_id":"a-1","event_type":"dependency_added","actor":"x","old_value":"","new_value":"Added dependency: a-1 blocks a-2","created_at":"2026-12-14T00:00:03Z"},
            {"id":"r2","issue_id":"a-1","event_type":"label_added","actor":"x","old_value":null,"new_value":null,"created_at":"2026-12-14T00:00:02Z"},
            {"id":"r1","issue_id":"a-1","event_type":"reopened","actor":"x","old_value":"","new_value":"","created_at":"2026-12-14T00:00:01Z"}
        ])));
        let changes: Vec<_> = events.into_iter().map(|(_, e)| e.change).collect();
        assert_eq!(
            changes,
            vec![
                Change::StatusChanged {
                    old: Status::Open,
                    new: Status::Open
                },
                Change::Note("label added".into()),
                Change::Note("Added dependency: a-1 blocks a-2".into()),
            ]
        );
    }
}
