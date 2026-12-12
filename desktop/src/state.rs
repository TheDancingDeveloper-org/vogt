//! Pure UI state, filtering, terminal grid projection, and key-to-PTY mapping.

use fluent_core::gpui::Modifiers;
use fluent_primitives::{CursorShape, TerminalCell, TerminalCursor, TerminalGrid};

use crate::client::VogtError;
use crate::models::{DecisionView, InboxEntry, SessionScreen, SessionSweepRow, WorkItem};

/// Top-level sections in the left navigation rail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NavSection {
    /// Live attention-ordered sessions and oversight actions.
    #[default]
    Sessions,
    /// Declared work items, details, transitions, and comments.
    Work,
    /// Server-owned inbox entries and pending decisions.
    Inbox,
    /// Live monospace terminal screen and input composer.
    Terminal,
    /// Engine operational status, core status, and collector coverage.
    Status,
    /// Server URL, bearer token, connection test, and theme controls.
    Settings,
}

impl NavSection {
    /// Stable identifier used in [`fluent_layout::Nav`] and accessibility selectors.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::Work => "work",
            Self::Inbox => "inbox",
            Self::Terminal => "terminal",
            Self::Status => "status",
            Self::Settings => "settings",
        }
    }

    /// Display label in the sidebar and page headers.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::Work => "Work Items",
            Self::Inbox => "Inbox & Decisions",
            Self::Terminal => "Live Terminal",
            Self::Status => "System Status",
            Self::Settings => "Connection & Settings",
        }
    }

    /// Bundled Fluent icon asset path.
    pub const fn icon(self) -> &'static str {
        match self {
            Self::Sessions => "icons/panel_open.svg",
            Self::Work => "icons/list_tree.svg",
            Self::Inbox => "icons/bell.svg",
            Self::Terminal => "icons/play.svg",
            Self::Status => "icons/signal.svg",
            Self::Settings => "icons/settings.svg",
        }
    }

    /// Resolve a sidebar id back into a [`NavSection`].
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "sessions" => Some(Self::Sessions),
            "work" => Some(Self::Work),
            "inbox" => Some(Self::Inbox),
            "terminal" => Some(Self::Terminal),
            "status" => Some(Self::Status),
            "settings" => Some(Self::Settings),
            _ => None,
        }
    }
}

/// Honest load state for every remote resource: never conflate errors or loading with empty data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LoadState<T> {
    /// Not yet requested (for example before a server is configured).
    #[default]
    Idle,
    /// Request is currently in flight.
    Loading,
    /// Fresh data returned by the server.
    Loaded(T),
    /// Server or transport reported an error.
    Error(VogtError),
}

impl<T> LoadState<T> {
    /// Borrow the loaded value when present.
    pub fn as_loaded(&self) -> Option<&T> {
        match self {
            Self::Loaded(val) => Some(val),
            _ => None,
        }
    }

    /// Borrow the error when present.
    pub fn as_error(&self) -> Option<&VogtError> {
        match self {
            Self::Error(err) => Some(err),
            _ => None,
        }
    }
}

/// Filter presets for the Sessions view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionFilter {
    #[default]
    All,
    Attention,
    Running,
    Hibernated,
}

impl SessionFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Attention, Self::Running, Self::Hibernated];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Attention => "Needs Attention",
            Self::Running => "Running",
            Self::Hibernated => "Hibernated",
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::All => "session-filter-all",
            Self::Attention => "session-filter-attention",
            Self::Running => "session-filter-running",
            Self::Hibernated => "session-filter-hibernated",
        }
    }
}

/// Filter presets for the Work Items view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkStateFilter {
    #[default]
    All,
    Open,
    InProgress,
    Blocked,
    Done,
}

impl WorkStateFilter {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Open,
        Self::InProgress,
        Self::Blocked,
        Self::Done,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Open => "Open",
            Self::InProgress => "In Progress",
            Self::Blocked => "Blocked",
            Self::Done => "Done",
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::All => "work-filter-all",
            Self::Open => "work-filter-open",
            Self::InProgress => "work-filter-in-progress",
            Self::Blocked => "work-filter-blocked",
            Self::Done => "work-filter-done",
        }
    }

    pub fn matches(self, state: &str) -> bool {
        match self {
            Self::All => true,
            Self::Open => state == "open",
            Self::InProgress => state == "in_progress",
            Self::Blocked => state == "blocked",
            Self::Done => state == "done" || state == "closed" || state == "wont_do",
        }
    }
}

/// Sub-tab inside the Inbox & Decisions view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InboxTab {
    #[default]
    Inbox,
    Decisions,
}

/// Whether a sweep row's attention level requires operator action.
pub fn needs_attention(attention: &str) -> bool {
    matches!(attention, "approval" | "blocked" | "waiting" | "stalled")
}

/// Filter session sweep rows by preset and free-text query.
pub fn filter_sessions<'a>(
    rows: &'a [SessionSweepRow],
    filter: SessionFilter,
    query: &str,
) -> Vec<&'a SessionSweepRow> {
    let q = query.trim().to_lowercase();
    rows.iter()
        .filter(|row| match filter {
            SessionFilter::All => true,
            SessionFilter::Attention => needs_attention(&row.attention),
            SessionFilter::Running => {
                row.attention == "running" || row.session.activity.as_deref() == Some("running")
            }
            SessionFilter::Hibernated => {
                row.attention == "hibernated"
                    || row.session.activity.as_deref() == Some("hibernated")
            }
        })
        .filter(|row| {
            if q.is_empty() {
                return true;
            }
            let haystack = format!(
                "{} {} {} {} {} {}",
                row.session.display_name(),
                row.session.work_item.as_deref().unwrap_or(""),
                row.session.work_item_title.as_deref().unwrap_or(""),
                row.session.project.as_deref().unwrap_or(""),
                row.attention,
                row.attention_reason
            )
            .to_lowercase();
            haystack.contains(&q)
        })
        .collect()
}

/// Filter declared work items by state preset and free-text query.
pub fn filter_work_items<'a>(
    items: &'a [WorkItem],
    filter: WorkStateFilter,
    query: &str,
) -> Vec<&'a WorkItem> {
    let q = query.trim().to_lowercase();
    items
        .iter()
        .filter(|item| filter.matches(&item.state))
        .filter(|item| {
            if q.is_empty() {
                return true;
            }
            let haystack = format!(
                "{} {} {} {} {} {}",
                item.r#ref,
                item.title,
                item.kind,
                item.state,
                item.priority,
                item.project_slug.as_deref().unwrap_or("")
            )
            .to_lowercase();
            haystack.contains(&q)
        })
        .collect()
}

/// Count inbox entries currently in the `active` triage state.
pub fn count_active_inbox(entries: &[InboxEntry]) -> usize {
    entries
        .iter()
        .filter(|e| e.triage_state.as_deref().unwrap_or("active") == "active")
        .count()
}

/// Count decisions still awaiting a person's answer.
pub fn count_pending_decisions(decisions: &[DecisionView]) -> usize {
    decisions.iter().filter(|d| d.state == "pending").count()
}

/// Project a [`SessionScreen`] snapshot (scrollback + visible rows + cursor) onto a
/// [`TerminalGrid`], replacing its contents cleanly without duplicating history across polls.
pub fn sync_screen_to_grid(screen: &SessionScreen, grid: &mut TerminalGrid) {
    let cols = usize::from(screen.cols).max(grid.cols()).max(40);
    let rows = usize::from(screen.rows)
        .max(screen.lines.len())
        .max(grid.rows())
        .max(1);

    let mut fresh = TerminalGrid::new(cols, rows);
    let style = TerminalCell::default();

    // Populate scrollback oldest-first by writing to the bottom row and scrolling up.
    if !screen.scrollback.is_empty() {
        let last_row = rows.saturating_sub(1);
        for line in &screen.scrollback {
            fresh.scroll_up(1);
            fresh.write_str(last_row, 0, line, style);
        }
        // Push the final scrollback line above the visible screen area.
        fresh.scroll_up(rows);
    }

    for (row_idx, line) in screen.lines.iter().enumerate() {
        if row_idx >= rows {
            break;
        }
        fresh.write_str(row_idx, 0, line, style);
    }

    fresh.set_cursor(TerminalCursor {
        row: usize::from(screen.cursor.row).min(rows.saturating_sub(1)),
        col: usize::from(screen.cursor.col).min(cols.saturating_sub(1)),
        shape: CursorShape::Block,
        blink: screen.alive,
        visible: screen.cursor.visible && screen.alive,
    });

    *grid = fresh;
}

/// Map a grabbed [`fluent_primitives::TerminalViewEvent::Key`] into `(text, submit)` for
/// `POST /api/sessions/{id}/input`. Returns `None` for bare modifiers or unmapped keys.
pub fn terminal_key_to_input(key: &str, modifiers: Modifiers) -> Option<(String, bool)> {
    if modifiers.control && !modifiers.alt && !modifiers.platform {
        let bytes = match key {
            "c" => "\u{0003}",
            "d" => "\u{0004}",
            "l" => "\u{000c}",
            "u" => "\u{0015}",
            "z" => "\u{001a}",
            _ => return None,
        };
        return Some((bytes.to_string(), false));
    }

    match key {
        "enter" => Some((String::new(), true)),
        "backspace" => Some(("\u{007f}".to_string(), false)),
        "tab" => Some(("\t".to_string(), false)),
        "space" => Some((" ".to_string(), false)),
        "up" => Some(("\u{001b}[A".to_string(), false)),
        "down" => Some(("\u{001b}[B".to_string(), false)),
        "right" => Some(("\u{001b}[C".to_string(), false)),
        "left" => Some(("\u{001b}[D".to_string(), false)),
        single if single.chars().count() == 1 && !modifiers.platform && !modifiers.alt => {
            if modifiers.shift {
                Some((single.to_uppercase(), false))
            } else {
                Some((single.to_string(), false))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{MockVogtClient, VogtApi};
    use crate::models::ScreenCursor;

    #[test]
    fn nav_section_roundtrips_ids() {
        for section in [
            NavSection::Sessions,
            NavSection::Work,
            NavSection::Inbox,
            NavSection::Terminal,
            NavSection::Status,
            NavSection::Settings,
        ] {
            assert_eq!(NavSection::from_id(section.id()), Some(section));
        }
        assert_eq!(NavSection::from_id("unknown"), None);
    }

    #[test]
    fn filters_sessions_and_work_items() {
        let mock = MockVogtClient::demo();
        let sweep = mock.sweep_sessions().expect("sweep");
        assert_eq!(
            filter_sessions(&sweep.rows, SessionFilter::All, "").len(),
            4
        );
        assert_eq!(
            filter_sessions(&sweep.rows, SessionFilter::Attention, "").len(),
            2
        );
        assert_eq!(
            filter_sessions(&sweep.rows, SessionFilter::Hibernated, "").len(),
            1
        );
        assert_eq!(
            filter_sessions(&sweep.rows, SessionFilter::All, "oversight").len(),
            1
        );

        let work = mock.list_work().expect("work");
        assert_eq!(
            filter_work_items(&work.items, WorkStateFilter::Blocked, "").len(),
            1
        );
        assert_eq!(
            filter_work_items(&work.items, WorkStateFilter::All, "fluent-gpui").len(),
            1
        );
    }

    #[test]
    fn sync_screen_to_grid_projects_lines_scrollback_and_cursor() {
        let screen = SessionScreen {
            id: "ses_1".to_string(),
            cols: 80,
            rows: 4,
            scrollback: vec!["old-line-1".to_string(), "old-line-2".to_string()],
            lines: vec![
                "Compiling vogt-desktop".to_string(),
                "Finished dev".to_string(),
                "$ ".to_string(),
            ],
            cursor: ScreenCursor {
                row: 2,
                col: 2,
                visible: true,
            },
            alive: true,
            ..SessionScreen::default()
        };

        let mut grid = TerminalGrid::new(80, 4);
        sync_screen_to_grid(&screen, &mut grid);

        assert_eq!(grid.cols(), 80);
        assert_eq!(grid.rows(), 4);
        assert!(grid.scrollback_len() >= 2);
        let text = grid.screen_text();
        assert!(text.contains("Compiling vogt-desktop"));
        assert!(text.contains("Finished dev"));
        assert_eq!(grid.cursor().row, 2);
        assert_eq!(grid.cursor().col, 2);
        assert!(grid.cursor().visible);
    }

    #[test]
    fn maps_terminal_keys_to_pty_input() {
        assert_eq!(
            terminal_key_to_input("enter", Modifiers::none()),
            Some((String::new(), true))
        );
        assert_eq!(
            terminal_key_to_input(
                "c",
                Modifiers {
                    control: true,
                    ..Modifiers::none()
                }
            ),
            Some(("\u{0003}".to_string(), false))
        );
        assert_eq!(
            terminal_key_to_input("a", Modifiers::none()),
            Some(("a".to_string(), false))
        );
        assert_eq!(
            terminal_key_to_input(
                "a",
                Modifiers {
                    shift: true,
                    ..Modifiers::none()
                }
            ),
            Some(("A".to_string(), false))
        );
        assert_eq!(terminal_key_to_input("shift", Modifiers::none()), None);
    }
}
