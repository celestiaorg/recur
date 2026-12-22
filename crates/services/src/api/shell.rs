use std::collections::BTreeMap;

use async_trait::async_trait;

use super::{IssuesView, ShellState};
use crate::Result;

/// ShellService is the read/write surface for ShellState.
/// SetShellState updates the in-memory snapshot immediately and coalesces disk
/// writes; Flush (window close) commits any pending snapshot so a quit inside
/// the debounce window still restores the last view.
#[async_trait]
pub trait ShellService: Send + Sync {
    /// Flush writes any coalesced snapshot to disk. Called from the window-close
    /// hook so ⌘Q does not depend on a UI flush. The lock is held
    /// across the write so overlapping flushes cannot share shell.json.tmp. A
    /// failed write keeps pending and retries with exponential backoff; only the
    /// first failure (and later recovery) is logged.
    async fn flush(&self) -> Result<()>;

    /// GetExpandedSchedules returns which schedule dashboard rows are expanded.
    /// Lives next to shell.json.
    async fn get_expanded_schedules(&self) -> Result<Vec<String>>;

    /// GetInsightsPeriod returns the saved Insights range granularity ("week",
    /// "month", "year"), or "" when none exists or the file is corrupt.
    async fn get_insights_period(&self) -> Result<String>;

    /// GetIssuesView returns the saved Issues view, or a zero value when none
    /// exists or the file is corrupt.
    async fn get_issues_view(&self) -> Result<IssuesView>;

    /// The machine each project's last new workspace was made on, by project; empty is this one.
    async fn get_runs_on(&self) -> Result<BTreeMap<String, String>>;

    /// The projects whose ports on other machines are forwarded by themselves.
    async fn get_forwarded_projects(&self) -> Result<Vec<String>>;

    /// GetShellState returns the last persisted shell, or a zero value when none
    /// exists (first run / corrupt file). The UI treats an empty View as
    /// "stay on the default Inbox" unless first-run routing sends Welcome.
    async fn get_shell_state(&self) -> Result<ShellState>;

    /// GetUIZoom returns the saved whole-UI zoom factor, or 1 when none exists or
    /// the file is corrupt.
    async fn get_ui_zoom(&self) -> Result<f32>;

    /// SetExpandedSchedules records expanded schedule dashboard rows.
    async fn set_expanded_schedules(&self, ids: &[String]) -> Result<()>;

    /// SetInsightsPeriod records the Insights range granularity next to shell.json.
    async fn set_insights_period(&self, period: &str) -> Result<()>;

    /// SetIssuesView records the Issues view next to shell.json.
    async fn set_issues_view(&self, v: &IssuesView) -> Result<()>;

    /// Whether a project's ports on other machines are forwarded by themselves.
    async fn set_forwarded_project(&self, project_id: &str, on: bool) -> Result<()>;

    /// Remembers the machine a project's new workspaces are made on.
    async fn set_runs_on(&self, project_id: &str, machine: &str) -> Result<()>;

    /// SetShellState records the current shell. Unknown views (including welcome)
    /// are ignored so a future client cannot wipe a good shell.json. The disk write
    /// is coalesced; call Flush on shutdown so the last snapshot is durable.
    async fn set_shell_state(&self, st: &ShellState) -> Result<()>;

    /// SetUIZoom records the whole-UI zoom factor, clamped to the step range.
    async fn set_ui_zoom(&self, zoom: f32) -> Result<()>;
}
