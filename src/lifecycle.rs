//! When did an issue start, pause, block or finish? Turns the timestamps
//! `bd` gives us (plus session feed events) into labelled moments the board
//! and detail overlay can show.

use chrono::{DateTime, Local, Utc};
use ratatui::style::Color;

use crate::app::App;
use crate::model::{Change, Issue, Status};
use crate::theme::Theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Opened,
    Started,
    Paused,
    Blocked,
    Deferred,
    Completed,
}

impl Kind {
    /// Board label: past tense, one word.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Kind::Opened => "opened",
            Kind::Started => "started",
            Kind::Paused => "paused",
            Kind::Blocked => "blocked",
            Kind::Deferred => "deferred",
            Kind::Completed => "done",
        }
    }

    pub(crate) fn color(self, theme: &Theme) -> Color {
        match self {
            Kind::Opened => theme.dim,
            Kind::Started => theme.yellow,
            Kind::Paused => theme.orange,
            Kind::Blocked => theme.cyan,
            Kind::Deferred => theme.dim,
            Kind::Completed => theme.green,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) kind: Kind,
    pub(crate) at: DateTime<Utc>,
}

impl Stamp {
    /// `started 3h`, `done 2d` — the board's compact form.
    pub(crate) fn short(&self, now: DateTime<Utc>) -> String {
        format!("{} {}", self.kind.label(), short_age(now, self.at))
    }
}

/// `45s`, `12m`, `3h`, `2d`, `5w`, then a calendar date for anything older
/// than about a quarter.
pub(crate) fn short_age(now: DateTime<Utc>, at: DateTime<Utc>) -> String {
    let secs = (now - at).num_seconds().max(0);
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        86_400..=1_209_599 => format!("{}d", secs / 86_400),
        1_209_600..=7_775_999 => format!("{}w", secs / 604_800),
        _ => at.with_timezone(&Local).format("%b %-d").to_string(),
    }
}

/// `2026-12-13 10:22` in the user's zone.
pub(crate) fn absolute(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// `1d 4h`, `35m` — a span between two moments.
pub(crate) fn duration(from: DateTime<Utc>, to: DateTime<Utc>) -> String {
    let mins = (to - from).num_minutes().max(0);
    match mins {
        0 => "<1m".to_string(),
        1..=59 => format!("{mins}m"),
        60..=1439 => format!("{}h {}m", mins / 60, mins % 60),
        _ => format!("{}d {}h", mins / 1440, (mins % 1440) / 60),
    }
}

/// When the last in-progress → open transition happened this session, if
/// the feed saw one.
fn paused_from_feed(app: &App, issue: &Issue) -> Option<DateTime<Utc>> {
    app.feed
        .iter()
        .filter(|e| e.issue_id == issue.id)
        .find_map(|e| match &e.change {
            Change::StatusChanged {
                old: Status::InProgress,
                new: Status::Open,
            } => Some(e.timestamp),
            _ => None,
        })
}

/// Since when an open issue has had an unmet blocker: the newest blocking
/// link, falling back to the issue's last update when `bd` omits link dates.
fn blocked_since(app: &App, issue: &Issue) -> Option<DateTime<Utc>> {
    app.unmet_blockers(issue)
        .map(|dep| dep.created_at)
        .max()
        .flatten()
        .or(issue.updated_at)
}

fn paused_at(app: &App, issue: &Issue) -> Option<DateTime<Utc>> {
    paused_from_feed(app, issue).or(issue.updated_at)
}

/// The moment that defines where the issue is right now, if its dates are
/// known. This is the one stamp every board row carries.
pub(crate) fn current(app: &App, issue: &Issue) -> Option<Stamp> {
    let (kind, at) = match &issue.status {
        Status::Closed => (Kind::Completed, issue.closed_at.or(issue.updated_at)),
        Status::InProgress => (
            Kind::Started,
            issue.started_at.or(issue.updated_at).or(issue.created_at),
        ),
        Status::Deferred => (Kind::Deferred, issue.updated_at.or(issue.created_at)),
        Status::Open if app.is_blocked(issue) => (Kind::Blocked, blocked_since(app, issue)),
        Status::Open if issue.started_at.is_some() || paused_from_feed(app, issue).is_some() => {
            (Kind::Paused, paused_at(app, issue))
        }
        Status::Open | Status::Other(_) => (Kind::Opened, issue.created_at),
    };
    at.map(|at| Stamp { kind, at })
}

/// Every known moment in the issue's life, oldest first, for the detail
/// overlay's timeline.
pub(crate) fn milestones(app: &App, issue: &Issue) -> Vec<Stamp> {
    let mut out = Vec::new();
    let mut push = |kind, at: Option<DateTime<Utc>>| {
        if let Some(at) = at {
            out.push(Stamp { kind, at });
        }
    };
    push(Kind::Opened, issue.created_at);
    push(Kind::Started, issue.started_at);
    match current(app, issue) {
        Some(s) if matches!(s.kind, Kind::Paused | Kind::Blocked | Kind::Deferred) => {
            push(s.kind, Some(s.at));
        }
        Some(s) if s.kind == Kind::Completed => push(Kind::Completed, Some(s.at)),
        _ => {}
    }
    out.sort_by_key(|s| s.at);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::RefreshOutcome;
    use crate::model::{Counts, FeedEvent};
    use std::path::PathBuf;

    fn ts(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn app_with(issues: Vec<serde_json::Value>) -> App {
        let mut app = App::new(PathBuf::from("/tmp"), "proj".into());
        app.apply_refresh(RefreshOutcome {
            issues: issues
                .into_iter()
                .map(|v| serde_json::from_value(v).unwrap())
                .collect(),
            counts: Counts::default(),
            events: Vec::new(),
            history_failures: 0,
            at: Utc::now(),
        });
        app
    }

    fn stamp_for(app: &App, id: &str) -> Stamp {
        current(app, &app.issues[app.by_id[id]]).unwrap()
    }

    #[test]
    fn each_status_reports_its_own_moment() {
        let app = app_with(vec![
            serde_json::json!({"id":"a-wip","status":"in_progress","created_at":"2026-12-01T00:00:00Z","started_at":"2026-12-02T00:00:00Z","updated_at":"2026-12-09T00:00:00Z"}),
            serde_json::json!({"id":"a-done","status":"closed","created_at":"2026-12-01T00:00:00Z","closed_at":"2026-12-05T00:00:00Z","updated_at":"2026-12-06T00:00:00Z"}),
            serde_json::json!({"id":"a-new","status":"open","created_at":"2026-12-03T00:00:00Z","updated_at":"2026-12-09T00:00:00Z"}),
            serde_json::json!({"id":"a-back","status":"open","created_at":"2026-12-01T00:00:00Z","started_at":"2026-12-02T00:00:00Z","updated_at":"2026-12-07T00:00:00Z"}),
        ]);
        let wip = stamp_for(&app, "a-wip");
        assert_eq!(
            (wip.kind, wip.at),
            (Kind::Started, ts("2026-12-02T00:00:00Z"))
        );
        let done = stamp_for(&app, "a-done");
        assert_eq!(
            (done.kind, done.at),
            (Kind::Completed, ts("2026-12-05T00:00:00Z"))
        );
        assert_eq!(stamp_for(&app, "a-new").kind, Kind::Opened);
        let back = stamp_for(&app, "a-back");
        assert_eq!(
            (back.kind, back.at),
            (Kind::Paused, ts("2026-12-07T00:00:00Z"))
        );
    }

    #[test]
    fn closed_without_closed_at_falls_back_to_updated_at() {
        let app = app_with(vec![
            serde_json::json!({"id":"a-done","status":"closed","updated_at":"2026-12-06T00:00:00Z"}),
        ]);
        assert_eq!(stamp_for(&app, "a-done").at, ts("2026-12-06T00:00:00Z"));
    }

    #[test]
    fn blocked_uses_the_newest_unmet_blocking_link() {
        let dep = |on: &str, at: &str| serde_json::json!({"issue_id":"a-b","depends_on_id":on,"type":"blocks","created_at":at});
        let app = app_with(vec![
            serde_json::json!({"id":"a-x","status":"open"}),
            serde_json::json!({"id":"a-y","status":"open"}),
            serde_json::json!({"id":"a-z","status":"closed"}),
            serde_json::json!({"id":"a-b","status":"open","created_at":"2026-12-01T00:00:00Z",
                "dependencies":[dep("a-x","2026-12-03T00:00:00Z"), dep("a-y","2026-12-08T00:00:00Z"), dep("a-z","2026-12-10T00:00:00Z")]}),
        ]);
        let s = stamp_for(&app, "a-b");
        assert_eq!((s.kind, s.at), (Kind::Blocked, ts("2026-12-08T00:00:00Z")));
    }

    #[test]
    fn feed_pause_event_beats_updated_at() {
        let mut app = app_with(vec![
            serde_json::json!({"id":"a-1","status":"open","updated_at":"2026-12-09T00:00:00Z"}),
        ]);
        app.feed.push_front(FeedEvent {
            issue_id: "a-1".into(),
            timestamp: ts("2026-12-08T12:00:00Z"),
            actor: None,
            change: Change::StatusChanged {
                old: Status::InProgress,
                new: Status::Open,
            },
            reason: None,
            derived: true,
        });
        let s = stamp_for(&app, "a-1");
        assert_eq!((s.kind, s.at), (Kind::Paused, ts("2026-12-08T12:00:00Z")));
    }

    #[test]
    fn milestones_are_chronological_and_include_completion() {
        let app = app_with(vec![
            serde_json::json!({"id":"a-1","status":"closed","created_at":"2026-12-01T00:00:00Z","started_at":"2026-12-02T00:00:00Z","closed_at":"2026-12-04T06:00:00Z"}),
        ]);
        let kinds: Vec<_> = milestones(&app, &app.issues[0])
            .iter()
            .map(|s| s.kind)
            .collect();
        assert_eq!(kinds, [Kind::Opened, Kind::Started, Kind::Completed]);
    }

    #[test]
    fn formats_ages_and_durations() {
        let now = ts("2026-12-13T12:00:00Z");
        assert_eq!(short_age(now, ts("2026-12-13T11:59:30Z")), "30s");
        assert_eq!(short_age(now, ts("2026-12-13T09:00:00Z")), "3h");
        assert_eq!(short_age(now, ts("2026-12-11T12:00:00Z")), "2d");
        assert_eq!(short_age(now, ts("2026-11-15T12:00:00Z")), "4w");
        assert_eq!(
            duration(ts("2026-12-01T00:00:00Z"), ts("2026-12-02T04:00:00Z")),
            "1d 4h"
        );
        assert_eq!(
            duration(ts("2026-12-01T00:00:00Z"), ts("2026-12-01T00:35:00Z")),
            "35m"
        );
    }
}
