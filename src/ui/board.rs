//! Tasks pane: issues grouped by status or by epic, with an optional
//! id/title search filter. This module is the single source of truth for
//! selectable-row order — `App::visible_row_count`/`selected_issue` and this
//! module's own `draw` all walk the same `rows()`, so selection, clamping,
//! and rendering can never disagree about what row N is. Every row is
//! selectable, group headers included, so a header can be folded/unfolded
//! from the keyboard.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState};
use ratatui::Frame;

use crate::app::{App, GroupBy, Mode};
use crate::model::{Issue, Status};
use crate::theme::Theme;

/// Issues untouched longer than this render dimmed (mock: `.row.stale`).
const STALE_AFTER_DAYS: i64 = 7;

enum Row<'a> {
    /// Section header. `key` identifies the group in `App::collapsed`;
    /// `issue` is the epic behind an epic header, so `⏎` can still open it.
    Group {
        line: Line<'a>,
        key: String,
        issue: Option<&'a Issue>,
    },
    /// issue, blocked, indented-as-epic-child
    Item(&'a Issue, bool, bool),
}

/// A live search overrides folding, otherwise a match inside a collapsed
/// group would be invisible.
fn is_collapsed(app: &App, key: &str) -> bool {
    app.search.is_empty() && app.collapsed.contains(key)
}

fn chevron(collapsed: bool) -> &'static str {
    if collapsed {
        "▸"
    } else {
        "▾"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bucket {
    Wip,
    Blocked,
    Open,
    Closed,
    Other,
}

const BUCKET_ORDER: [(Bucket, &str); 5] = [
    (Bucket::Wip, "IN PROGRESS"),
    (Bucket::Blocked, "BLOCKED"),
    (Bucket::Open, "OPEN"),
    (Bucket::Closed, "CLOSED"),
    (Bucket::Other, "OTHER"),
];

fn bucket_for(status: &Status, blocked: bool) -> Bucket {
    match status {
        Status::InProgress => Bucket::Wip,
        Status::Open if blocked => Bucket::Blocked,
        Status::Open => Bucket::Open,
        Status::Closed => Bucket::Closed,
        Status::Deferred | Status::Other(_) => Bucket::Other,
    }
}

fn rows_by_status(app: &App) -> Vec<Row<'_>> {
    let mut out = Vec::new();
    for (bucket, label) in BUCKET_ORDER {
        let mut group: Vec<&Issue> = app
            .issues
            .iter()
            .filter(|issue| bucket_for(&issue.status, app.is_blocked(issue)) == bucket)
            .collect();
        if group.is_empty() {
            continue;
        }
        group.sort_by(|a, b| a.id.cmp(&b.id));
        let key = format!("status:{label}");
        let collapsed = is_collapsed(app, &key);
        out.push(Row::Group {
            line: Line::from(Span::styled(
                format!("{} {label} ({})", chevron(collapsed), group.len()),
                Style::default().fg(app.theme.dimmer),
            )),
            key,
            issue: None,
        });
        if collapsed {
            continue;
        }
        for issue in group {
            out.push(Row::Item(issue, app.is_blocked(issue), false));
        }
    }
    out
}

/// Resolves an issue's epic: its `parent` field, falling back to the
/// dotted-id prefix (`x.1` → `x`) when `parent` is absent and an issue with
/// that id actually exists — a bare id-prefix match with no such issue is
/// just a coincidence, not a relationship.
fn effective_parent<'a>(issue: &'a Issue, app: &'a App) -> Option<&'a str> {
    if let Some(parent) = issue.parent.as_deref() {
        return Some(parent);
    }
    let prefix = issue.id.rfind('.').map(|idx| &issue.id[..idx])?;
    app.by_id.contains_key(prefix).then_some(prefix)
}

/// `(closed, total)` child counts per epic id, computed independently of the
/// current grouping mode. `rows_by_epic` needs this too, but it already has
/// the children grouped while building headers there; this is for
/// `Status`-grouped views, where an epic renders as a plain `Row::Item` with
/// no children map nearby.
fn epic_counts(app: &App) -> std::collections::HashMap<&str, (usize, usize)> {
    let mut counts: std::collections::HashMap<&str, (usize, usize)> =
        std::collections::HashMap::new();
    for issue in &app.issues {
        if let Some(parent) = effective_parent(issue, app) {
            let entry = counts.entry(parent).or_insert((0, 0));
            entry.1 += 1;
            if issue.status == Status::Closed {
                entry.0 += 1;
            }
        }
    }
    counts
}

/// Subtask-completion bar for an epic, e.g. `▓▓▓░░ 3/5`. Color reads at a
/// glance: fully closed is `green`, partially closed is `yellow`, untouched
/// is `dim`.
fn epic_bar(closed: usize, total: usize, theme: &Theme) -> Span<'static> {
    const WIDTH: usize = 5;
    if total == 0 {
        return Span::styled("(no subtasks)", Style::default().fg(theme.dimmer));
    }
    let filled = ((closed * WIDTH) as f32 / total as f32).round() as usize;
    let filled = filled.min(WIDTH);
    let bar: String = "▓".repeat(filled) + &"░".repeat(WIDTH - filled);
    let color = if closed == total {
        theme.green
    } else if closed > 0 {
        theme.yellow
    } else {
        theme.dim
    };
    Span::styled(
        format!("{bar} {closed}/{total}"),
        Style::default().fg(color),
    )
}

/// Which of the 3 mini-bar segments a leaf task's own status fills.
fn stage_fill(status: &Status) -> usize {
    match status {
        Status::Open => 1,
        Status::InProgress => 2,
        Status::Closed => 3,
        Status::Deferred | Status::Other(_) => 0,
    }
}

/// 3-stage open→wip→done mini bar for a leaf task, tinted to match its icon
/// color (including the blocked cyan) so bar and icon never disagree.
fn mini_bar(fill: usize, color: Color) -> Span<'static> {
    const SEGMENTS: usize = 3;
    let fill = fill.min(SEGMENTS);
    let bar: String = "▰".repeat(fill) + &"▱".repeat(SEGMENTS - fill);
    Span::styled(bar, Style::default().fg(color))
}

/// Epics are issues at least one other issue resolves to via
/// `effective_parent` — this covers both `issue_type: epic` and any task
/// that merely happens to have subtasks, matching what the spec calls "epic
/// tree (parent field...)" rather than trusting `issue_type` alone.
fn rows_by_epic(app: &App) -> Vec<Row<'_>> {
    let mut children: std::collections::HashMap<&str, Vec<&Issue>> =
        std::collections::HashMap::new();
    for issue in &app.issues {
        if let Some(parent) = effective_parent(issue, app) {
            children.entry(parent).or_default().push(issue);
        }
    }

    let mut epics: Vec<&Issue> = app
        .issues
        .iter()
        .filter(|issue| children.contains_key(issue.id.as_str()) || issue.issue_type == "epic")
        .collect();
    epics.sort_by(|a, b| a.id.cmp(&b.id));

    let mut out = Vec::new();
    for epic in &epics {
        let mut kids = children.remove(epic.id.as_str()).unwrap_or_default();
        kids.sort_by(|a, b| a.id.cmp(&b.id));
        let total = kids.len();
        let closed = kids.iter().filter(|k| k.status == Status::Closed).count();
        let key = format!("epic:{}", epic.id);
        let collapsed = is_collapsed(app, &key);
        out.push(Row::Group {
            line: Line::from(vec![
                Span::styled(
                    format!("{} ", chevron(collapsed)),
                    Style::default().fg(app.theme.dimmer),
                ),
                Span::styled(epic.id.clone(), Style::default().fg(app.theme.magenta)),
                Span::styled(
                    format!(" {}", epic.title),
                    Style::default().fg(app.theme.dimmer),
                ),
                Span::raw("  "),
                epic_bar(closed, total, &app.theme),
            ]),
            key,
            issue: Some(epic),
        });
        if collapsed {
            continue;
        }
        for child in kids {
            out.push(Row::Item(child, app.is_blocked(child), true));
        }
    }

    let epic_ids: std::collections::HashSet<&str> = epics.iter().map(|e| e.id.as_str()).collect();
    let mut orphans: Vec<&Issue> = app
        .issues
        .iter()
        .filter(|issue| !epic_ids.contains(issue.id.as_str()))
        .filter(|issue| {
            effective_parent(issue, app)
                .map(|parent| !epic_ids.contains(parent))
                .unwrap_or(true)
        })
        .collect();
    if !orphans.is_empty() {
        orphans.sort_by(|a, b| a.id.cmp(&b.id));
        let key = "epic:(no epic)".to_string();
        let collapsed = is_collapsed(app, &key);
        out.push(Row::Group {
            line: Line::from(Span::styled(
                format!("{} (no epic) ({})", chevron(collapsed), orphans.len()),
                Style::default().fg(app.theme.dimmer),
            )),
            key,
            issue: None,
        });
        if !collapsed {
            for issue in orphans {
                out.push(Row::Item(issue, app.is_blocked(issue), true));
            }
        }
    }
    out
}

/// Drops group headers that end up with no matching children, so a live
/// search never leaves a heading floating over nothing.
fn apply_search<'a>(rows: Vec<Row<'a>>, query: &str) -> Vec<Row<'a>> {
    if query.is_empty() {
        return rows;
    }
    let query = query.to_lowercase();
    let mut out = Vec::with_capacity(rows.len());
    let mut pending_group = None;
    for row in rows {
        match row {
            Row::Group { .. } => pending_group = Some(row),
            Row::Item(issue, ..) => {
                let haystack = format!("{} {}", issue.id, issue.title).to_lowercase();
                if !haystack.contains(&query) {
                    continue;
                }
                if let Some(group) = pending_group.take() {
                    out.push(group);
                }
                out.push(row);
            }
        }
    }
    out
}

fn rows(app: &App) -> Vec<Row<'_>> {
    let raw = match app.group_by {
        GroupBy::Status => rows_by_status(app),
        GroupBy::Epic => rows_by_epic(app),
    };
    apply_search(raw, &app.search)
}

/// Number of selectable rows (group headers and issues) — used by `App` to
/// clamp `selected` after a refresh or a key press.
pub(crate) fn row_count(app: &App) -> usize {
    rows(app).len()
}

/// The issue at `app.selected` under the current grouping/search: an item's
/// own issue, or the epic behind an epic header. `None` on a plain header or
/// once the list is empty (e.g. a search with no matches).
pub(crate) fn selected_issue(app: &App) -> Option<&Issue> {
    match rows(app).into_iter().nth(app.selected)? {
        Row::Item(issue, ..) => Some(issue),
        Row::Group { issue, .. } => issue,
    }
}

/// Header row index and key of the group the cursor is in: the cursor row
/// itself when it is a header, else the nearest header above it.
pub(crate) fn group_at(app: &App) -> Option<(usize, String)> {
    let all_rows = rows(app);
    let upto = (app.selected + 1).min(all_rows.len());
    all_rows[..upto]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, row)| match row {
            Row::Group { key, .. } => Some((idx, key.clone())),
            Row::Item(..) => None,
        })
}

pub(crate) fn header_index(app: &App, key: &str) -> Option<usize> {
    rows(app)
        .iter()
        .position(|row| matches!(row, Row::Group { key: k, .. } if k == key))
}

/// Keys of every group header currently on screen.
pub(crate) fn group_keys(app: &App) -> Vec<String> {
    rows(app)
        .into_iter()
        .filter_map(|row| match row {
            Row::Group { key, .. } => Some(key),
            Row::Item(..) => None,
        })
        .collect()
}

pub(crate) fn is_group_row(app: &App, idx: usize) -> bool {
    matches!(rows(app).get(idx), Some(Row::Group { .. }))
}

/// Row index (`app.selected`-space) under a click at absolute terminal
/// `row` inside the rendered board `area` — `None` for blank space or a
/// click outside the currently visible scroll window.
///
/// `draw` renders the `List` from a fresh `ListState::default()` every
/// frame (offset always starts at 0), so ratatui's own scroll-into-view
/// logic recomputes the same "just enough offset to keep the selection
/// visible" each time. This reproduces that computation to know which list
/// position a screen row corresponds to.
pub(crate) fn ordinal_at_row(app: &App, area: Rect, row: u16) -> Option<usize> {
    let inner_top = area.y + 1;
    let inner_h = area.height.saturating_sub(2) as usize;
    if row < inner_top || inner_h == 0 {
        return None;
    }
    let clicked_row = (row - inner_top) as usize;

    let total = rows(app).len();
    let selected_pos = app.selected.min(total.checked_sub(1)?);
    let offset = if selected_pos < inner_h {
        0
    } else {
        selected_pos + 1 - inner_h
    };
    let list_pos = offset + clicked_row;
    (list_pos < total).then_some(list_pos)
}

/// `text` cut to `max` terminal columns, ending in `…` when shortened.
fn truncate(text: &str, max: usize) -> String {
    if Span::raw(text).width() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in text.chars() {
        let cw = Span::raw(c.to_string()).width();
        if w + cw + 1 > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Background mix of yellow behind the row of the task being worked on.
const CURRENT_TINT: f32 = 0.14;

fn is_stale(issue: &Issue) -> bool {
    issue
        .updated_at
        .map(|at| (chrono::Utc::now() - at).num_days() > STALE_AFTER_DAYS)
        .unwrap_or(false)
}

/// `Status` has variants beyond the four glyphs in the spec's hard
/// constraints (`deferred`, and the `Other` catch-all); both get a distinct,
/// clearly-secondary glyph so this match can stay exhaustive.
fn glyph(status: &Status, blocked: bool, theme: &Theme) -> (&'static str, Color) {
    if blocked {
        return ("❄", theme.cyan);
    }
    match status {
        Status::Open => ("○", theme.fg),
        Status::InProgress => ("◐", theme.yellow),
        Status::Closed => ("✓", theme.green),
        Status::Deferred => ("·", theme.dim),
        Status::Other(_) => ("?", theme.dim),
    }
}

fn priority_span(priority: Option<i32>, theme: &Theme) -> Option<Span<'static>> {
    priority.map(|p| {
        let color = match p {
            0 => theme.red,
            1 => theme.orange,
            _ => theme.dim,
        };
        Span::styled(format!("● P{p}"), Style::default().fg(color))
    })
}

pub(crate) fn draw(f: &mut Frame, area: Rect, app: &App) {
    let all_rows = rows(app);
    let epic_progress = epic_counts(app);
    let total_rows = all_rows.len();
    let mut items = Vec::with_capacity(total_rows);
    let now = chrono::Utc::now();

    for (row_idx, row) in all_rows.into_iter().enumerate() {
        match row {
            Row::Group { mut line, .. } => {
                if row_idx == app.selected {
                    for span in &mut line.spans {
                        span.style = span.style.fg(app.theme.highlight_fg);
                    }
                }
                items.push(ListItem::new(line));
            }
            Row::Item(issue, blocked, indented) => {
                // `List::highlight_style` only patches the *line's* style —
                // spans with their own explicit fg (every span below has
                // one) always win over it. Without this, a stale/closed
                // row's dimmed text stays dim even once selected, which read
                // as "almost unreadable" against `sel_bg`. So the selected
                // row's text color is forced here instead of relying on
                // `highlight_style` to do it.
                let is_selected = row_idx == app.selected;

                let (icon, icon_color) = glyph(&issue.status, blocked, &app.theme);
                let stale = is_stale(issue);
                let id_color = if is_selected {
                    app.theme.highlight_fg
                } else if stale {
                    app.theme.dimmer
                } else {
                    app.theme.dim
                };
                let closed = issue.status == Status::Closed;
                let wip = issue.status == Status::InProgress;
                let is_current = app.current_issue().is_some_and(|c| c.id == issue.id);
                let title_color = if is_selected {
                    app.theme.highlight_fg
                } else if wip {
                    app.theme.yellow
                } else if stale || closed {
                    app.theme.dimmer
                } else {
                    app.theme.fg
                };
                let mut title_style = Style::default().fg(title_color);
                if closed {
                    title_style = title_style.add_modifier(Modifier::CROSSED_OUT);
                }
                if is_current {
                    title_style = title_style.add_modifier(Modifier::BOLD);
                }

                let indent = if indented { "    " } else { "  " };
                let mut spans = vec![
                    if is_current {
                        // The marker sits in the last indent column, so rows keep their alignment.
                        let pad = &indent[..indent.len() - 1];
                        Span::styled(
                            format!("{pad}▶"),
                            Style::default()
                                .fg(app.theme.yellow)
                                .add_modifier(Modifier::BOLD),
                        )
                    } else {
                        Span::raw(indent)
                    },
                    Span::styled(icon, Style::default().fg(icon_color)),
                    Span::raw(" "),
                    Span::styled(issue.id.clone(), Style::default().fg(id_color)),
                    Span::raw(" "),
                ];
                let mut tail = vec![Span::raw("  ")];
                match epic_progress.get(issue.id.as_str()) {
                    Some(&(closed, total)) => tail.push(epic_bar(closed, total, &app.theme)),
                    None if issue.issue_type == "epic" => tail.push(epic_bar(0, 0, &app.theme)),
                    None => tail.push(mini_bar(stage_fill(&issue.status), icon_color)),
                }
                if let Some(prio) = priority_span(issue.priority, &app.theme) {
                    tail.push(Span::raw("  "));
                    tail.push(prio);
                }
                if let Some(stamp) = crate::lifecycle::current(app, issue) {
                    let color = if is_selected {
                        app.theme.highlight_fg
                    } else {
                        stamp.kind.color(&app.theme)
                    };
                    tail.push(Span::raw("  "));
                    tail.push(Span::styled(stamp.short(now), Style::default().fg(color)));
                }
                // Shorten the title so the bar, priority and timestamp stay on screen.
                let used: usize = spans.iter().chain(&tail).map(Span::width).sum();
                let room = (area.width as usize).saturating_sub(2 + used).max(8);
                spans.push(Span::styled(truncate(&issue.title, room), title_style));
                spans.extend(tail);

                let mut item = ListItem::new(Line::from(spans));
                let pulse = app.issue_pulse(&issue.id);
                let base = app.theme.bg.unwrap_or(Color::Rgb(0, 0, 0));
                if pulse > 0.0 && !is_selected {
                    let flash = crate::theme::lerp_rgb(base, app.theme.yellow, pulse);
                    item = item.style(Style::default().bg(flash));
                } else if is_current && !is_selected {
                    let tint = crate::theme::lerp_rgb(base, app.theme.yellow, CURRENT_TINT);
                    item = item.style(Style::default().bg(tint));
                }
                items.push(item);
            }
        }
    }

    let mut state = ListState::default();
    if app.selected < total_rows {
        state.select(Some(app.selected));
    }

    let mode_label = match app.group_by {
        GroupBy::Status => "status",
        GroupBy::Epic => "epic",
    };
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.border))
        .title(format!(" TASKS · {mode_label} "))
        .title_top(
            Line::from(Span::styled(
                "[e]pic [s]tatus",
                Style::default().fg(app.theme.dimmer),
            ))
            .right_aligned(),
        );
    if app.mode == Mode::Search || !app.search.is_empty() {
        block = block.title_bottom(
            Line::from(Span::styled(
                format!("/{}", app.search),
                Style::default().fg(app.theme.yellow),
            ))
            .left_aligned(),
        );
    }
    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .bg(app.theme.sel_bg)
            .fg(app.theme.highlight_fg)
            .add_modifier(Modifier::BOLD),
    );

    f.render_stateful_widget(list, area, &mut state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, RefreshOutcome};
    use crate::model::{Counts, Dependency};
    use std::path::PathBuf;

    fn issue(id: &str, status: &str, priority: i32) -> Issue {
        serde_json::from_value(
            serde_json::json!({ "id": id, "status": status, "priority": priority }),
        )
        .unwrap()
    }

    fn app_with(issues: Vec<Issue>) -> App {
        let mut app = App::new(PathBuf::from("/tmp"), "proj".into());
        app.apply_refresh(RefreshOutcome {
            issues,
            counts: Counts::default(),
            events: Vec::new(),
            history_failures: 0,
            at: chrono::Utc::now(),
        });
        app
    }

    fn group_labels(rows: &[Row<'_>]) -> Vec<String> {
        rows.iter()
            .filter_map(|r| match r {
                Row::Group { line, .. } => Some(line.to_string()),
                Row::Item(..) => None,
            })
            .collect()
    }

    #[test]
    fn buckets_are_ordered_wip_blocked_open_closed() {
        let app = app_with(vec![
            issue("a-closed", "closed", 2),
            issue("a-open", "open", 2),
            issue("a-wip", "in_progress", 2),
        ]);
        let labels = group_labels(&rows(&app));
        assert_eq!(
            labels,
            vec!["▾ IN PROGRESS (1)", "▾ OPEN (1)", "▾ CLOSED (1)"]
        );
    }

    #[test]
    fn blocked_open_issue_lands_in_blocked_bucket() {
        let mut blocked_issue = issue("a-1", "open", 1);
        blocked_issue.dependencies.push(Dependency {
            issue_id: "a-1".to_string(),
            depends_on_id: "a-2".to_string(),
            dep_type: "blocks".to_string(),
            created_at: None,
            created_by: None,
            metadata: String::new(),
        });
        let app = app_with(vec![blocked_issue, issue("a-2", "open", 2)]);
        let labels = group_labels(&rows(&app));
        assert!(labels.contains(&"▾ BLOCKED (1)".to_string()));
        // BLOCKED + OPEN headers, one issue under each.
        assert_eq!(row_count(&app), 4);
    }

    #[test]
    fn epic_grouping_nests_children_and_buckets_orphans() {
        let mut epic = issue("proj-1", "open", 1);
        epic.issue_type = "epic".to_string();
        let mut child = issue("proj-1.1", "open", 2);
        child.parent = Some("proj-1".to_string());
        // Dotted-id fallback: no explicit `parent`, but `proj-1.2` prefix
        // resolves to an existing issue.
        let fallback_child = issue("proj-1.2", "open", 2);
        let orphan = issue("proj-9", "open", 3);

        let mut app = app_with(vec![epic, child, fallback_child, orphan]);
        app.group_by = GroupBy::Epic;

        let all = rows(&app);
        let labels = group_labels(&all);
        assert_eq!(labels, vec!["▾ proj-1   ░░░░░ 0/2", "▾ (no epic) (1)"]);
        let item_ids: Vec<&str> = all
            .iter()
            .filter_map(|r| match r {
                Row::Item(issue, _, _) => Some(issue.id.as_str()),
                Row::Group { .. } => None,
            })
            .collect();
        assert_eq!(item_ids, vec!["proj-1.1", "proj-1.2", "proj-9"]);
    }

    #[test]
    fn collapsed_group_hides_its_items_but_keeps_its_header_and_count() {
        let mut app = app_with(vec![
            issue("a-open", "open", 2),
            issue("a-closed", "closed", 2),
            issue("b-closed", "closed", 2),
        ]);
        app.collapsed.insert("status:CLOSED".to_string());
        let all = rows(&app);
        assert_eq!(group_labels(&all), vec!["▾ OPEN (1)", "▸ CLOSED (2)"]);
        // OPEN header + a-open + collapsed CLOSED header; closed items hidden.
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn search_expands_collapsed_groups_so_matches_stay_visible() {
        let mut app = app_with(vec![issue("a-closed", "closed", 2)]);
        app.collapsed.insert("status:CLOSED".to_string());
        app.search = "a-closed".to_string();
        assert_eq!(row_count(&app), 2);
    }

    #[test]
    fn folding_from_an_item_parks_the_cursor_on_its_header_and_unfolds_back() {
        let mut app = app_with(vec![
            issue("a-1", "open", 2),
            issue("a-2", "open", 2),
            issue("z-wip", "in_progress", 2),
        ]);
        // Rows: 0 IN PROGRESS, 1 z-wip, 2 OPEN, 3 a-1, 4 a-2.
        app.selected = 4;
        app.set_group_collapsed(Some(true));
        assert_eq!(app.selected, 2, "cursor lands on the OPEN header");
        assert_eq!(row_count(&app), 3);

        app.set_group_collapsed(Some(false));
        assert_eq!(app.selected, 2, "unfolding leaves the cursor on the header");
        assert_eq!(row_count(&app), 5);
    }

    #[test]
    fn epic_header_opens_the_epic_but_a_status_header_does_not() {
        let mut epic = issue("proj-1", "open", 1);
        epic.issue_type = "epic".to_string();
        let mut child = issue("proj-1.1", "open", 2);
        child.parent = Some("proj-1".to_string());
        let mut app = app_with(vec![epic, child]);

        app.selected = 0; // OPEN header
        assert!(selected_issue(&app).is_none());

        app.group_by = GroupBy::Epic;
        app.selected = 0; // proj-1 header
        assert_eq!(selected_issue(&app).unwrap().id, "proj-1");
    }

    #[test]
    fn toggle_all_folds_everything_then_unfolds_it() {
        let mut app = app_with(vec![issue("a-1", "open", 2), issue("a-2", "closed", 2)]);
        app.selected = 1; // a-1
        app.apply_action(crate::app::Action::ToggleAllGroups);
        assert_eq!(row_count(&app), 2, "just the two headers");
        assert_eq!(app.selected, 0, "cursor stays in the OPEN group");
        app.apply_action(crate::app::Action::ToggleAllGroups);
        assert_eq!(row_count(&app), 4);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn search_filters_items_and_drops_empty_groups() {
        let app = app_with(vec![issue("a-open", "open", 2), issue("b-open", "open", 2)]);
        let mut app = app;
        app.search = "a-open".to_string();
        let all = rows(&app);
        assert_eq!(row_count(&app), 2);
        let labels = group_labels(&all);
        assert_eq!(labels, vec!["▾ OPEN (2)"]);
    }

    #[test]
    fn selected_issue_tracks_app_selected_through_filtering() {
        let mut app = app_with(vec![issue("a-open", "open", 2), issue("b-open", "open", 2)]);
        app.selected = 2; // 0 = OPEN header
        assert_eq!(selected_issue(&app).unwrap().id, "b-open");
        app.search = "a-open".to_string();
        app.selected = 1;
        assert_eq!(selected_issue(&app).unwrap().id, "a-open");
    }

    #[test]
    fn ordinal_at_row_follows_ratatui_scroll_into_view() {
        let mut app = app_with(vec![
            issue("a-1", "open", 2),
            issue("a-2", "open", 2),
            issue("a-3", "open", 2),
            issue("a-4", "open", 2),
            issue("a-5", "open", 2),
        ]);
        // List positions: 0=group header, 1..=5 = a-1..a-5.
        app.selected = 5; // a-5, the last row
        let area = Rect::new(0, 0, 30, 5); // inner height 3
                                           // selected(5) >= inner_h(3), so offset = 5 + 1 - 3 = 3: the
                                           // header and a-1/a-2 scroll off, a-3 becomes the top visible row.
        assert_eq!(ordinal_at_row(&app, area, 1), Some(3)); // a-3
        assert_eq!(ordinal_at_row(&app, area, 2), Some(4)); // a-4
        assert_eq!(ordinal_at_row(&app, area, 3), Some(5)); // a-5
        assert_eq!(ordinal_at_row(&app, area, 0), None); // top border
        assert_eq!(ordinal_at_row(&app, area, 4), None); // bottom border
    }
}
