//! Loading the app's data and keeping it live: the initial load, event wiring and the store
//! helpers. Event handlers here update the shared stores only; a view that needs an
//! event's details (session deltas, PR comments, …) subscribes to `Services::subscribe` itself.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use gpui_kit::{AppContext, AsyncApp, Context, Task, WeakEntity};
use recur_domain::{
    AttentionCounts, BriefingSnapshot, Group, OpenPathResult, Pr, Project, Workspace,
    WorkspaceState,
};
use recur_services::AppEvent;
use recur_services::api::{SandboxAction, SandboxState};
use recur_services::events::{AttentionUpdated, MachinesChanged, PrUpdated, WorkspaceUpdated};
use recur_ui::widgets::ToastKind;

use crate::pr::{PrLifecycle, keep_merged_pr, pr_lifecycle};
use crate::pr_commits::keep_commit_files;
use crate::state::{AppState, INBOX_DISMISSED_KEY, InboxDismissal, ShellEvent, call, toast};
use crate::topics::Topics;
use crate::workspace_nav::unique_by_id;

/// Matches the engine's `githubPRSyncMinInterval`, so a dashboard revisit skips the call.
pub const GITHUB_PR_SYNC_MIN: Duration = Duration::from_secs(30);
const BRIEFING_REFRESH_DELAY: Duration = Duration::from_millis(120);
/// Ask Recur has no workspace row: its running ids bucket here so workspace seeding and
/// pruning cannot wipe them, and they never join `workspaces_running`.
const APP_AGENTS_BUCKET: &str = "app";

/// A backend event re-emitted after [`AppState::apply_event`] applied it, so a view's handler
/// reads the updated stores.
#[derive(Clone, Debug)]
pub struct AppliedEvent(pub AppEvent);

impl gpui_kit::EventEmitter<AppliedEvent> for AppState {}

/// An agent counts as running for the sidebar indicator while it is mid-turn.
pub fn is_agent_running_status(status: &str) -> bool {
    matches!(status, "working" | "directing" | "planning" | "replanning")
}

/// The synthetic `agents_running` id for an Ask Recur tab.
pub fn app_chat_agent_id(code: &str) -> String {
    format!("app-{}", if code.is_empty() { "APP" } else { code })
}

fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

fn merge_synced_pr(prev: &Pr, mut p: Pr) -> Pr {
    if p.workspace_id.is_empty() {
        p.workspace_id = prev.workspace_id.clone();
    }
    if p.project_id.is_empty() {
        p.project_id = prev.project_id.clone();
    }
    if p.comments.is_none() {
        p.comments = prev.comments.clone();
    }
    if p.files.is_none() {
        p.files = prev.files.clone();
    }
    p.commits = match p.commits.take() {
        Some(c) => keep_commit_files(prev.commits.as_ref(), Some(c)),
        None => prev.commits.clone(),
    };
    p.pending_comments = prev.pending_comments.clone();
    p
}

fn clean_counts(m: Option<BTreeMap<String, i64>>) -> BTreeMap<String, i64> {
    m.unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| *v > 0)
        .collect()
}

/// A save is taken soon after a turn.
const SAVE_LOOK: std::time::Duration = std::time::Duration::from_secs(6);

impl AppState {
    fn note_git_warning(&mut self, warning: &str, cx: &mut Context<Self>) {
        let w = warning.trim();
        if w.is_empty() || self.git_warned {
            return;
        }
        self.git_warned = true;
        toast(ToastKind::Error, w.to_string(), cx);
    }

    /// `applyAttention`.
    pub(crate) fn apply_attention(&mut self, raw: AttentionCounts) {
        self.attention = crate::state::Attention {
            unseen: raw.unseen,
            inbox_unread: raw.inbox_unread,
            dock: raw.dock,
            app_unseen: raw.app_unseen,
            by_workspace: clean_counts(raw.by_workspace),
            by_project: clean_counts(raw.by_project),
        };
    }

    // ---- workspaces ----

    /// `setWorkspacesFromList`: a list snapshot without wiping fresher live diff stats.
    pub fn set_workspaces_from_list(&mut self, list: Vec<Workspace>, cx: &mut Context<Self>) {
        let incoming = unique_by_id(&list, true)
            .into_iter()
            .filter(|w| !self.dropped_workspace_ids.contains(&w.id))
            .map(|mut w| {
                if let Some(live) = self.live_diff.get(&w.id) {
                    w.diff = *live;
                }
                w
            })
            .collect();
        self.workspaces = incoming;
        cx.notify();
    }

    /// `upsertWorkspace`: insert a workspace the UI just created. An existing row is kept:
    /// `workspace.updated` may already have patched it.
    pub fn upsert_workspace(&mut self, mut ws: Workspace, cx: &mut Context<Self>) {
        if ws.id.is_empty() || ws.archived {
            return;
        }
        self.dropped_workspace_ids.remove(&ws.id);
        if let Some(live) = self.live_diff.get(&ws.id) {
            ws.diff = *live;
        }
        if !self.workspaces.iter().any(|w| w.id == ws.id) {
            self.workspaces.insert(0, ws);
            cx.notify();
        }
    }

    /// Replace a row in place (a service call returned the fresh workspace).
    pub fn replace_workspace(&mut self, ws: Workspace, cx: &mut Context<Self>) {
        if let Some(w) = self.workspaces.iter_mut().find(|w| w.id == ws.id) {
            *w = ws;
            cx.notify();
        }
    }

    /// Fold an update result's workspace into its row (`{ ...l, ...res.workspace }`).
    pub fn patch_workspace_after_update(&mut self, ws: Workspace, cx: &mut Context<Self>) {
        self.replace_workspace(ws, cx);
    }

    /// `linkWorkspaceIssue`: one workspace per issue, so the link moves; the Issues list
    /// refreshes once the backend assigned it.
    pub fn link_workspace_issue(
        &mut self,
        workspace_id: &str,
        issue: recur_domain::IssueRef,
        cx: &mut Context<Self>,
    ) {
        if workspace_id.is_empty() || issue.source.is_empty() || issue.id.is_empty() {
            return;
        }
        for w in self.workspaces.iter_mut() {
            if w.id == workspace_id {
                w.issue = Some(issue.clone());
            } else if w
                .issue
                .as_ref()
                .is_some_and(|i| i.source == issue.source && i.id == issue.id)
            {
                w.issue = None;
            }
        }
        cx.notify();
        let services = self.services.clone();
        let id = workspace_id.to_string();
        cx.spawn(async move |this, cx| {
            if services
                .workspaces
                .set_workspace_issue(&id, &issue)
                .await
                .is_ok()
            {
                let _ = this.update(cx, |s, cx| {
                    s.issues_stale += 1;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// `unlinkWorkspaceIssue`.
    pub fn unlink_workspace_issue(&mut self, workspace_id: &str, cx: &mut Context<Self>) {
        let services = self.services.clone();
        let id = workspace_id.to_string();
        cx.spawn(async move |this, cx| {
            if call(
                cx,
                services.workspaces.clear_workspace_issue(&id),
                "Could not unlink issue",
            )
            .await
            .is_some()
            {
                let _ = this.update(cx, |s, cx| {
                    if let Some(w) = s.workspaces.iter_mut().find(|w| w.id == id) {
                        w.issue = None;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Insert or replace a row (`OpenMainWorkspace`).
    pub fn put_workspace(&mut self, ws: Workspace, cx: &mut Context<Self>) {
        match self.workspaces.iter_mut().find(|w| w.id == ws.id) {
            Some(w) => *w = ws,
            None => self.workspaces.push(ws),
        }
        cx.notify();
    }

    /// `dropWorkspace`: gone from the live list (delete / discard / modal cancel). A stale
    /// list or event must not resurrect it.
    pub fn drop_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        if !id.is_empty() {
            self.dropped_workspace_ids.insert(id.to_string());
        }
        self.live_diff.remove(id);
        self.workspaces.retain(|w| w.id != id);
        cx.emit(ShellEvent::WorkspaceGone(id.to_string()));
        cx.notify();
    }

    /// `pruneWorkspaceClientState`: release per-workspace UI caches after Remove (the worktree
    /// is gone; the archived row may remain).
    pub fn prune_workspace_client_state(&mut self, id: &str, cx: &mut Context<Self>) {
        self.live_diff.remove(id);
        cx.emit(ShellEvent::WorkspaceGone(id.to_string()));
    }

    fn fetch_workspace(&mut self, id: String, cx: &mut Context<Self>) {
        if id.is_empty() || self.dropped_workspace_ids.contains(&id) {
            return;
        }
        self.fetching_workspace.insert(id.clone());
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let got = services.workspaces.get_workspace(&id).await;
                let again = this
                    .update(cx, |s, cx| {
                        if s.refetch_workspace.remove(&id) {
                            return true;
                        }
                        if let Ok(ws) = got
                            && !s.dropped_workspace_ids.contains(&id)
                            && !ws.archived
                        {
                            // An engine-added project (Ask Recur's create_project) arrives
                            // as its working-copy row.
                            if !s.projects.iter().any(|p| p.id == ws.project_id) {
                                s.refresh_projects(cx).detach();
                            }
                            if let Some(w) = s.workspaces.iter_mut().find(|w| w.id == ws.id) {
                                w.policy_id = ws.policy_id;
                                s.changed(Topics::WORKSPACES, cx);
                            } else {
                                s.upsert_workspace(ws, cx);
                            }
                        }
                        false
                    })
                    .unwrap_or(false);
                if !again {
                    break;
                }
            }
            let _ = this.update(cx, |s, _| s.fetching_workspace.remove(&id));
        })
        .detach();
    }

    /// `hideWorkspacesNow`: mark the rows removed at once (leaving the detail view if one is on
    /// screen) and return the originals.
    fn hide_workspaces_now(&mut self, ids: &[String], cx: &mut Context<Self>) -> Vec<Workspace> {
        let viewing =
            self.view == crate::ViewName::Detail && ids.contains(&self.selected_workspace_id);
        // The pending editor session lands before the archive call.
        if viewing && let Some(flush) = self.session_flusher.clone() {
            flush(cx);
        }
        let mut originals = Vec::new();
        for w in self.workspaces.iter_mut() {
            if ids.contains(&w.id) {
                originals.push(w.clone());
                *w = mark_removed(w);
            }
        }
        if viewing {
            self.go(crate::ViewName::Briefing, None, cx);
        }
        cx.notify();
        originals
    }

    /// Hide the row at once (leaving the detail
    /// view if it is on screen), archive it, and restore the list on failure.
    pub fn remove_workspace(&mut self, id: &str, cx: &mut Context<Self>) -> Task<bool> {
        if id.is_empty() {
            return Task::ready(false);
        }
        let ids = vec![id.to_string()];
        let original = self.hide_workspaces_now(&ids, cx).pop();
        let services = self.services.clone();
        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            finish_remove(&this, &services, &id, original, false, &[], cx).await
        })
    }

    /// `removeWorkspaces`: archive several workspaces one after another and toast once.
    pub fn remove_workspaces(&mut self, ids: &[String], cx: &mut Context<Self>) -> Task<usize> {
        let mut unique: Vec<String> = Vec::new();
        for id in ids {
            if !id.is_empty() && !unique.contains(id) {
                unique.push(id.clone());
            }
        }
        if unique.len() == 1 {
            let one = self.remove_workspace(&unique[0], cx);
            return cx.spawn(async move |_, _| usize::from(one.await));
        }
        if unique.is_empty() {
            return Task::ready(0);
        }
        let originals = self.hide_workspaces_now(&unique, cx);
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            let mut n = 0;
            for (i, id) in unique.iter().enumerate() {
                let original = originals.iter().find(|w| &w.id == id).cloned();
                let pending = unique.get(i + 1..).unwrap_or_default();
                if finish_remove(&this, &services, id, original, true, pending, cx).await {
                    n += 1;
                }
            }
            let _ = this.update(cx, |_, cx| match n {
                0 => {}
                1 => toast(ToastKind::Success, "Workspace removed", cx),
                n => toast(ToastKind::Success, format!("{n} workspaces removed"), cx),
            });
            n
        })
    }

    // ---- projects ----

    /// `upsertProject`: fold one project into the live list (autosave / OpenPath).
    pub fn upsert_project(&mut self, p: Project, cx: &mut Context<Self>) {
        if p.id.is_empty() {
            return;
        }
        match self.projects.iter_mut().find(|x| x.id == p.id) {
            Some(x) => *x = p,
            None => self.projects.push(p),
        }
        cx.notify();
    }

    /// `refreshProjects`: re-stamp `isGit` (and the rest) without a full reload.
    pub fn refresh_projects(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(list) = services.projects.list_projects().await {
                let _ = this.update(cx, |s, cx| {
                    s.projects = unique_by_id(&list, true);
                    cx.notify();
                });
            }
        })
    }

    /// `openMainWorkspace`: open a project's working copy, creating its main workspace on
    /// first use (re-stamping `isGit` on the way). `unless_scan_moved` skips the navigation
    /// once the keyboard scan has moved on.
    pub fn open_main_workspace(
        &mut self,
        project_id: &str,
        unless_scan_moved: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let home = self.place(project_id).unwrap_or_default();
        self.open_main_workspace_at(&home, project_id, unless_scan_moved, cx)
    }

    /// The working copy on the machine `key` (empty is this one).
    pub fn open_main_workspace_at(
        &mut self,
        key: &str,
        project_id: &str,
        unless_scan_moved: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        self.refresh_projects(cx).detach();
        let services = self.services.at(key, project_id);
        let pid = project_id.to_string();
        cx.spawn(async move |this, cx| {
            let opened = async { services?.workspaces.open_main_workspace(&pid).await };
            let Some(ws) = call(cx, opened, "Could not open the main working copy").await else {
                return;
            };
            let _ = this.update(cx, |s, cx| {
                let id = ws.id.clone();
                s.put_workspace(ws, cx);
                if unless_scan_moved.is_some_and(|seq| s.scan_event.seq != seq) {
                    return;
                }
                s.open_workspace(&id, false, cx);
            });
        })
    }

    /// `setProjectHidden`: persist a project's sidebar hidden flag.
    pub fn set_project_hidden(
        &mut self,
        project_id: &str,
        hidden: bool,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let Some(mut p) = self.project(project_id).cloned() else {
            return Task::ready(());
        };
        p.hidden = hidden;
        let services = self.services.clone();
        let id = project_id.to_string();
        cx.spawn(async move |this, cx| {
            if let Some(saved) = call(
                cx,
                services.projects.update_project_run_config(&p),
                "Could not save project view",
            )
            .await
            {
                let _ = this.update(cx, |s, cx| {
                    if let Some(x) = s.projects.iter_mut().find(|x| x.id == id) {
                        x.hidden = saved.hidden;
                    }
                    cx.notify();
                });
            }
        })
    }

    /// Patch a project row (a sidebar toggle returned the saved project).
    pub fn update_project(
        &mut self,
        id: &str,
        f: impl FnOnce(&mut Project),
        cx: &mut Context<Self>,
    ) {
        if let Some(p) = self.projects.iter_mut().find(|p| p.id == id) {
            f(p);
            cx.notify();
        }
    }

    /// Replace the project order (sidebar drag reorder).
    pub fn set_projects(&mut self, list: Vec<Project>, cx: &mut Context<Self>) {
        self.projects = list;
        cx.notify();
    }

    pub fn set_project_groups(
        &mut self,
        list: Vec<recur_domain::ProjectGroup>,
        cx: &mut Context<Self>,
    ) {
        self.project_groups = list;
        cx.notify();
    }

    pub fn set_settings(&mut self, settings: recur_domain::Settings, cx: &mut Context<Self>) {
        self.settings = Some(settings);
        self.on_settings_changed(cx);
        cx.notify();
    }

    // ---- PRs ----

    /// The revision of PR `id`'s row: it moves whenever the row changes, so a view keeps what
    /// it derived from a PR (tens of MB with its patches) until then.
    pub fn pr_rev(&self, id: &str) -> u64 {
        self.pr_revs.get(id).copied().unwrap_or(0)
    }

    fn bump_pr(&mut self, id: &str) {
        self.pr_rev_seq += 1;
        self.pr_revs.insert(id.to_string(), self.pr_rev_seq);
    }

    /// A view replaced PR `id`'s row in place.
    pub fn pr_row_changed(&mut self, id: &str, cx: &mut Context<Self>) {
        self.bump_pr(id);
        self.changed(Topics::PRS, cx);
    }

    /// `githubPRSyncDue`.
    pub fn github_pr_sync_due(&self) -> bool {
        self.last_github_pr_sync
            .is_none_or(|at| at.elapsed() >= GITHUB_PR_SYNC_MIN)
    }

    /// `setPRsFromSync`: rows come without commits/files (GetPR loads those), so loaded ones
    /// stay; pending comments are client-only.
    pub fn set_prs_from_sync(&mut self, list: Vec<Pr>, cx: &mut Context<Self>) {
        self.last_github_pr_sync = Some(Instant::now());
        self.set_prs_from_list(list, cx);
    }

    fn set_prs_from_list(&mut self, list: Vec<Pr>, cx: &mut Context<Self>) {
        let prev: BTreeMap<&str, &Pr> = self.prs.iter().map(|p| (p.id.as_str(), p)).collect();
        let next: Vec<Pr> = list
            .into_iter()
            .map(|p| match prev.get(p.id.as_str()) {
                Some(old) => merge_synced_pr(old, p),
                None => p,
            })
            .collect();
        // A sweep usually brings back what the store has: every view reads the store.
        if next != self.prs {
            let mut touched: Vec<String> = next
                .iter()
                .filter(|p| prev.get(p.id.as_str()).is_none_or(|o| *o != *p))
                .map(|p| p.id.clone())
                .collect();
            let kept: BTreeSet<&str> = next.iter().map(|p| p.id.as_str()).collect();
            touched.extend(
                prev.keys()
                    .filter(|id| !kept.contains(*id))
                    .map(|id| id.to_string()),
            );
            self.prs = next;
            for id in touched {
                self.bump_pr(&id);
            }
            self.changed(Topics::PRS, cx);
        }
    }

    /// `mergeProjectPRsSync`: one project's rows from a sweep still in flight.
    pub fn merge_project_prs_sync(&mut self, list: Vec<Pr>, cx: &mut Context<Self>) {
        if list.is_empty() {
            return;
        }
        let mut incoming: Vec<Option<Pr>> = list.into_iter().map(Some).collect();
        let mut touched = Vec::new();
        for prev in self.prs.iter_mut() {
            if let Some(slot) = incoming
                .iter_mut()
                .find(|p| p.as_ref().is_some_and(|p| p.id == prev.id))
                && let Some(p) = slot.take()
            {
                let merged = merge_synced_pr(prev, p);
                if merged != *prev {
                    *prev = merged;
                    touched.push(prev.id.clone());
                }
            }
        }
        for p in incoming.into_iter().flatten() {
            touched.push(p.id.clone());
            self.prs.push(p);
        }
        if !touched.is_empty() {
            for id in touched {
                self.bump_pr(&id);
            }
            self.changed(Topics::PRS, cx);
        }
    }

    /// `upsertPR`: merge a full PR, inserting unknown ones.
    pub fn upsert_pr(&mut self, mut pr: Pr, cx: &mut Context<Self>) {
        let id = pr.id.clone();
        match self.prs.iter_mut().find(|p| p.id == pr.id) {
            None => self.prs.push(pr),
            Some(prev) => {
                pr.commits = keep_commit_files(
                    prev.commits.as_ref(),
                    pr.commits.take().or_else(|| prev.commits.clone()),
                );
                *prev = keep_merged_pr(Some(prev), pr);
            }
        }
        self.bump_pr(&id);
        self.changed(Topics::PRS, cx);
    }

    /// Convert a PR to a draft or mark it ready: shown at once, and put back when the forge
    /// refuses.
    pub fn set_pr_draft(&mut self, id: &str, draft: bool, cx: &mut Context<Self>) -> Task<()> {
        let Some(prev) = self.pr(id).map(|p| p.draft) else {
            return Task::ready(());
        };
        self.update_pr(id, |p| p.draft = draft, cx);
        let services = self.services.clone();
        let id = id.to_string();
        cx.spawn(async move |state, cx| {
            let fail = if draft {
                "Convert to draft failed"
            } else {
                "Mark ready failed"
            };
            let updated = crate::call(cx, services.prs.set_pr_draft(&id, draft), fail).await;
            let _ = state.update(cx, |s, cx| match updated {
                Some(mut u) => {
                    u.draft = draft;
                    let uid = u.id.clone();
                    s.update_pr(&uid, |p| *p = u, cx);
                    let msg = if draft {
                        "Converted to draft"
                    } else {
                        "Ready for review"
                    };
                    crate::toast(recur_ui::widgets::ToastKind::Success, msg, cx);
                }
                None => s.update_pr(&id, |p| p.draft = prev, cx),
            });
        })
    }

    pub fn update_pr(&mut self, id: &str, f: impl FnOnce(&mut Pr), cx: &mut Context<Self>) {
        if let Some(p) = self.prs.iter_mut().find(|p| p.id == id) {
            f(p);
            self.bump_pr(id);
            self.changed(Topics::PRS, cx);
        }
    }

    fn fetch_and_upsert_pr(&mut self, pr_id: String, cx: &mut Context<Self>) {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(full) = services.prs.get_pr(&pr_id).await
                && !full.id.is_empty()
            {
                let _ = this.update(cx, |s, cx| s.upsert_pr(full, cx));
            }
        })
        .detach();
    }

    fn apply_pr_updated(&mut self, d: PrUpdated, cx: &mut Context<Self>) {
        if d.pr_id.is_empty() {
            return;
        }
        let Some(prev) = self.prs.iter_mut().find(|p| p.id == d.pr_id) else {
            // Engine-created PRs are not in the store yet.
            self.fetch_and_upsert_pr(d.pr_id, cx);
            self.schedule_briefing_refresh(cx);
            return;
        };
        // In place: a PR with its files and commits can be tens of MB.
        let kept = (pr_lifecycle(Some(prev)) == Some(PrLifecycle::Merged))
            .then(|| (prev.state.clone(), prev.group.clone()));
        let next = prev;
        macro_rules! take {
            ($($f:ident),*) => { $( if let Some(v) = d.$f { next.$f = v; } )* };
        }
        take!(
            state,
            group,
            checks_ok,
            has_checks,
            file_count,
            title,
            number,
            when,
            diff,
            behind_base,
            updating_base,
            branch,
            base,
            workspace_id,
            project_id,
            mergeable,
            merge_state_status,
            review_decision
        );
        if let Some(v) = d.review_requested {
            next.review_requested = v;
        }
        if let Some(v) = d.attention_reasons {
            next.attention_reasons = v;
        }
        if let Some(v) = d.participants {
            next.participants = v;
        }
        if let Some(v) = d.reviewers {
            next.reviewers = v;
        }
        if let Some(v) = d.allowed_merge_methods {
            next.allowed_merge_methods = v;
        }
        if let Some(v) = d.pending_comments {
            next.pending_comments = v;
        }
        if let Some(v) = d.draft {
            next.draft = v;
        }
        if let Some((state, group)) = kept
            && pr_lifecycle(Some(next)) != Some(PrLifecycle::Merged)
        {
            next.state = state;
            next.group = group;
        }
        self.bump_pr(&d.pr_id);
        self.schedule_briefing_refresh(cx);
        self.changed(Topics::PRS, cx);
    }

    // ---- agents running ----

    fn publish_agents_running(&mut self) {
        // What a machine last said is over once nothing of it is connected.
        let live: Vec<(&String, _)> = self
            .running_agent_ids
            .iter()
            .filter(|(ws, _)| *ws == APP_AGENTS_BUCKET || !self.runs_nothing(ws))
            .collect();
        let workspaces = live
            .iter()
            .filter(|(ws, agents)| !agents.is_empty() && *ws != APP_AGENTS_BUCKET)
            .map(|(ws, _)| (*ws).clone())
            .collect();
        let agents = live.iter().flat_map(|(_, a)| a.iter().cloned()).collect();
        (self.workspaces_running, self.agents_running) = (workspaces, agents);
    }

    fn set_agent_running(&mut self, workspace_id: &str, agent_id: &str, running: bool) {
        if workspace_id.is_empty() || agent_id.is_empty() {
            return;
        }
        self.agent_event_seq += 1;
        self.workspace_agent_event_seq
            .insert(workspace_id.to_string(), self.agent_event_seq);
        let set = match self.running_agent_ids.get_mut(workspace_id) {
            Some(set) => set,
            None if running => self
                .running_agent_ids
                .entry(workspace_id.to_string())
                .or_default(),
            None => return,
        };
        if running {
            set.insert(agent_id.to_string());
        } else {
            set.remove(agent_id);
        }
        if set.is_empty() {
            self.running_agent_ids.remove(workspace_id);
        }
        self.publish_agents_running();
    }

    fn clear_workspace_agents_running(&mut self, workspace_id: &str) {
        if self.running_agent_ids.remove(workspace_id).is_none() {
            return;
        }
        self.workspace_agent_event_seq.remove(workspace_id);
        self.publish_agents_running();
    }

    /// `seedAgentsRunning`: hydrate the running dots from persisted agent status so a reload
    /// mid-turn shows them before the next event.
    fn seed_agents_running(&mut self, list: &[Workspace], cx: &mut Context<Self>) {
        let mut ids: BTreeMap<String, Vec<String>> = BTreeMap::from([(String::new(), Vec::new())]);
        for w in list.iter().filter(|w| !w.archived) {
            let key = self.place(&w.id).unwrap_or_default();
            ids.entry(key).or_default().push(w.id.clone());
        }
        for (machine, ids) in ids {
            self.seed_machine_agents(&machine, ids, cx);
        }
    }

    /// One machine's, so a slow one holds up no other.
    fn seed_machine_agents(&mut self, machine: &str, ids: Vec<String>, cx: &mut Context<Self>) {
        let machine = machine.to_string();
        let gen_ = self
            .agents_running_seed_gen
            .entry(machine.clone())
            .or_default();
        *gen_ += 1;
        let gen_ = *gen_;
        let started_at = self.agent_event_seq;
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            let mut snaps = Vec::with_capacity(ids.len());
            for id in ids {
                let agents = services
                    .agents
                    .list_loop_agents(&id)
                    .await
                    .unwrap_or_default();
                snaps.push((id, agents));
            }
            let _ = this.update(cx, |s, cx| {
                if s.agents_running_seed_gen.get(&machine) != Some(&gen_) {
                    return;
                }
                for (id, agents) in snaps {
                    if s.workspace_agent_event_seq.get(&id).copied().unwrap_or(0) > started_at {
                        continue;
                    }
                    let set: BTreeSet<String> = agents
                        .iter()
                        .filter(|a| is_agent_running_status(&a.status) && !a.id.is_empty())
                        .map(|a| a.id.clone())
                        .collect();
                    if set.is_empty() {
                        s.running_agent_ids.remove(&id);
                    } else {
                        s.running_agent_ids.insert(id, set);
                    }
                }
                let current: BTreeSet<&str> = s
                    .workspaces
                    .iter()
                    .filter(|w| !w.archived)
                    .map(|w| w.id.as_str())
                    .collect();
                let gone: Vec<String> = s
                    .running_agent_ids
                    .keys()
                    .filter(|id| *id != APP_AGENTS_BUCKET && !current.contains(id.as_str()))
                    .cloned()
                    .collect();
                for id in gone {
                    s.running_agent_ids.remove(&id);
                    s.workspace_agent_event_seq.remove(&id);
                }
                s.publish_agents_running();
                cx.notify();
            });
        })
        .detach();
    }

    // ---- briefing, inbox, usage ----

    fn schedule_briefing_refresh(&mut self, cx: &mut Context<Self>) {
        if self.briefing_refresh.is_some() {
            return;
        }
        let services = self.services.clone();
        self.briefing_refresh = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BRIEFING_REFRESH_DELAY).await;
            // Detached: dropping the handle would cancel this task before the fetch answers.
            let _ = this.update(cx, |s, _| s.briefing_refresh.take().map(Task::detach));
            if let Ok(b) = services.briefing.get_briefing().await {
                let _ = this.update(cx, |s, cx| s.set_briefing(b, cx));
            }
        }));
    }

    fn set_briefing(&mut self, briefing: BriefingSnapshot, cx: &mut Context<Self>) {
        if self.briefing == briefing {
            return;
        }
        let before = self.inbox_dismissals.len();
        self.inbox_dismissals.retain(|id, dismissal| {
            briefing
                .workspaces
                .iter()
                .flatten()
                .any(|brief| &brief.workspace_id == id && *dismissal == InboxDismissal::from(brief))
        });
        if self.inbox_dismissals.len() != before {
            self.save_inbox_dismissals();
        }
        self.briefing = briefing;
        self.changed(Topics::BRIEFING, cx);
    }

    pub fn inbox_dismissed(&self, id: &str) -> bool {
        self.inbox_dismissals.contains_key(id)
    }

    pub fn has_inbox_dismissals(&self) -> bool {
        !self.inbox_dismissals.is_empty()
    }

    pub fn toggle_inbox_dismissal(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.inbox_dismissals.remove(id).is_none() {
            let Some(brief) = self
                .briefing
                .workspaces
                .iter()
                .flatten()
                .find(|brief| brief.workspace_id == id)
            else {
                return;
            };
            self.inbox_dismissals.insert(id.to_owned(), brief.into());
        }
        self.save_inbox_dismissals();
        self.changed(Topics::BRIEFING, cx);
    }

    fn save_inbox_dismissals(&mut self) {
        if self.inbox_dismissals.is_empty() {
            self.storage.remove(INBOX_DISMISSED_KEY);
        } else {
            self.storage.set(
                INBOX_DISMISSED_KEY,
                serde_json::to_string(&self.inbox_dismissals).expect("serialize Inbox dismissals"),
            );
        }
    }

    fn reload_inbox(&mut self, cx: &mut Context<Self>) {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(ib) = services.inbox.get_inbox().await {
                let _ = this.update(cx, |s, cx| s.set_inbox(ib, cx));
            }
        })
        .detach();
    }

    /// Replace the inbox (a view marked items read).
    pub fn set_inbox(&mut self, inbox: Vec<recur_domain::InboxItem>, cx: &mut Context<Self>) {
        if self.inbox != inbox {
            self.inbox = inbox;
            self.changed(Topics::INBOX, cx);
        }
    }

    /// `prefetchProviderUsage`: fill the sidebar meter after first paint (collect can take
    /// seconds and may prompt the keychain).
    pub fn prefetch_provider_usage(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(s) = services.settings.get_provider_usage().await {
                let _ = this.update(cx, |st, cx| {
                    if st.provider_usage.as_ref() != Some(&s) {
                        st.provider_usage = Some(s);
                        st.changed(Topics::USAGE, cx);
                    }
                });
            }
        })
    }

    /// `refreshProviderUsage`: force a collect.
    pub fn refresh_provider_usage(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(s) = services.settings.refresh_provider_usage().await {
                let _ = this.update(cx, |st, cx| {
                    if st.provider_usage.as_ref() != Some(&s) {
                        st.provider_usage = Some(s);
                        st.changed(Topics::USAGE, cx);
                    }
                });
            }
        })
    }

    // ---- boot ----

    /// `loadInitial`: pull the dataset into the stores. Resolves once the first paint has what
    /// it needs; the slower extras (usage, GitHub sync, running dots, briefing, prompts) follow.
    pub fn load_initial(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            let loaded = async {
                let pj = services.projects.list_projects().await?;
                let pg = services.projects.list_project_groups().await?;
                let lp = services.workspaces.list_workspaces().await?;
                let pr = services.prs.list_prs().await?;
                let ib = services.inbox.get_inbox().await?;
                let pol = services.policy.get_policy().await?;
                let st = services.settings.get_settings().await?;
                let res = services.settings.get_resource().await?;
                let att = services.workspaces.attention_counts().await.ok();
                let dock = services
                    .terminal
                    .list_terminal_dock_chrome()
                    .await
                    .unwrap_or_default();
                let label = services
                    .settings
                    .get_instance_label()
                    .await
                    .unwrap_or_default();
                let on = services.shell.get_runs_on().await.unwrap_or_default();
                let forwarded = services.shell.get_forwarded_projects().await;
                let forwarded = forwarded.unwrap_or_default();
                Ok::<_, recur_services::Error>((
                    pj, pg, lp, pr, ib, pol, st, res, att, dock, label, on, forwarded,
                ))
            }
            .await;
            let (pj, pg, lp, pr, ib, pol, st, res, att, dock, label, on, forwarded) = match loaded {
                Ok(v) => v,
                Err(err) => {
                    let msg = format!("Failed to load Recur: {}", err.message);
                    let _ = this.update(cx, |s, cx| {
                        toast(ToastKind::Error, msg.clone(), cx);
                        s.booted = true;
                        cx.notify();
                    });
                    return Err(err.message);
                }
            };
            let _ = this.update(cx, |s, cx| {
                s.projects = unique_by_id(&pj, true);
                s.project_groups = unique_by_id(&pg, true);
                s.set_workspaces_from_list(lp.clone(), cx);
                if let Some(cards) = &mut s.briefing.workspaces {
                    cards.retain(|b| lp.iter().any(|w| w.id == b.workspace_id));
                }
                s.prs = pr;
                for id in s.prs.iter().map(|p| p.id.clone()).collect::<Vec<_>>() {
                    s.bump_pr(&id);
                }
                s.inbox = ib;
                if let Some(att) = att {
                    s.apply_attention(att);
                }
                s.policy = Some(pol);
                s.settings = Some(st);
                s.on_settings_changed(cx);
                s.instance_label = label.trim().to_string();
                s.runs_on = on;
                s.forwarded = forwarded.into_iter().collect();
                s.note_git_warning(&res.git_warning, cx);
                s.resource = Some(res);
                s.dock.apply(&dock);
                s.prefetch_provider_usage(cx).detach();
                if s.github_pr_sync_due() {
                    s.sync_github_prs(cx);
                }
                s.seed_agents_running(&lp, cx);
                s.schedule_briefing_load(cx);
                s.reload_pending_prompts(cx);
                s.booted = true;
                cx.notify();
            });
            Ok(())
        })
    }

    /// `machines.changed`: a machine's state, and the merged lists when its rows changed too.
    fn machines_changed(&mut self, m: &MachinesChanged, cx: &mut Context<Self>) {
        self.machines = self.services.machines.list();
        self.read_moves();
        let rows = self.read_sandboxes();
        self.tell_safe(cx);
        self.publish_agents_running();
        if m.moves || m.sandboxes {
            cx.notify();
            if rows {
                self.reload_sandbox_rows(cx);
            }
            return;
        }
        if self.read_known() {
            self.chat.catalog.rev += 1;
        }
        cx.notify();
        let shown = self.selected_workspace_id.clone();
        self.refresh_save(&shown, cx);
        if !m.rows {
            // The counts leave a machine out while it is out of reach.
            self.schedule_briefing_load(cx);
            return;
        }
        let services = self.services.clone();
        let key = m.machine.clone();
        self.schedules_version += 1;
        cx.spawn(async move |this, cx| {
            let loaded = async {
                let pj = services.projects.list_projects().await?;
                let pg = services.projects.list_project_groups().await?;
                let lp = services.workspaces.list_workspaces().await?;
                let pr = services.prs.list_prs().await?;
                let ib = services.inbox.get_inbox().await?;
                let att = services.workspaces.attention_counts().await?;
                let dock = services.terminal.list_terminal_dock_chrome().await?;
                Ok::<_, recur_services::Error>((pj, pg, lp, pr, ib, att, dock))
            }
            .await;
            let Ok((pj, pg, lp, pr, ib, att, dock)) = loaded else {
                return;
            };
            let _ = this.update(cx, |s, cx| {
                s.projects = unique_by_id(&pj, true);
                s.project_groups = unique_by_id(&pg, true);
                let theirs = |id: &str| s.place(id).as_ref() == Some(&key);
                let ids = lp.iter().filter(|w| !w.archived && theirs(&w.id));
                let ids = ids.map(|w| w.id.clone()).collect();
                s.set_workspaces_from_list(lp, cx);
                s.set_prs_from_list(pr, cx);
                s.set_inbox(ib, cx);
                s.apply_attention(att);
                s.changed(Topics::ATTENTION, cx);
                let theirs = |id: &str| s.place(id).as_ref() == Some(&key);
                let dock: Vec<_> = dock
                    .into_iter()
                    .filter(|d| theirs(&d.workspace_id))
                    .collect();
                s.dock.apply(&dock);
                s.schedule_briefing_load(cx);
                s.reload_pending_prompts(cx);
                if s.machines.iter().any(|m| m.key == key) {
                    s.seed_machine_agents(&key, ids, cx);
                } else if !s.selected_workspace_id.is_empty()
                    && s.workspace(&s.selected_workspace_id).is_none()
                {
                    s.go(crate::ViewName::Briefing, None, cx);
                    s.selected_workspace_id.clear();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sync_github_prs(&mut self, cx: &mut Context<Self>) {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(list) = services.prs.sync_github_prs().await {
                let _ = this.update(cx, |s, cx| s.set_prs_from_sync(list, cx));
            }
        })
        .detach();
    }

    fn schedule_briefing_load(&mut self, cx: &mut Context<Self>) {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(b) = services.briefing.get_briefing().await {
                let _ = this.update(cx, |s, cx| s.set_briefing(b, cx));
            }
        })
        .detach();
    }

    /// Permission and ask_user prompts only arrive as events, so a reload mid-turn rebuilds
    /// the queues.
    pub(crate) fn reload_pending_prompts(&mut self, cx: &mut Context<Self>) {
        let services = self.services.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(q) = services.permissions.list_pending_permissions().await {
                let _ = this.update(cx, |s, cx| {
                    s.permission_requests = q;
                    cx.notify();
                });
            }
            if let Ok(q) = services.questions.list_pending_questions().await {
                let _ = this.update(cx, |s, cx| {
                    s.user_questions = q;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// `wireEvents`: subscribe to the backend and keep the shared stores live. Idempotent.
    pub fn wire_events(&mut self, cx: &mut Context<Self>) {
        if self.event_bridge.is_some() {
            return;
        }
        // `wireFileIndexEvents`: the index starts from the explorer's excludes.
        self.sync_file_index_exclude(cx);
        let mut events = self.services.subscribe();
        self.event_bridge = Some(cx.spawn(
            async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| {
                while let Some(ev) = events.recv().await {
                    let applied = this.update(cx, |s, cx| {
                        s.apply_event(ev.clone(), cx);
                        cx.emit(AppliedEvent(ev));
                    });
                    if applied.is_err() {
                        break;
                    }
                }
            },
        ));
    }

    /// One backend event's effect on the shared stores.
    pub fn apply_event(&mut self, ev: AppEvent, cx: &mut Context<Self>) {
        match ev {
            AppEvent::WorkspaceEvent(e) => {
                if e.workspace_id.is_empty() {
                    return;
                }
                if let Some(w) = self.workspaces.iter_mut().find(|w| w.id == e.workspace_id) {
                    let last = strip_tags(&e.event.text);
                    if w.last != last {
                        w.last = last;
                        self.changed(Topics::WORKSPACES, cx);
                    }
                }
            }
            AppEvent::WorkspaceUpdated(d) => {
                self.apply_workspace_updated(std::sync::Arc::unwrap_or_clone(d), cx)
            }
            AppEvent::WorkspaceDeleted(d) => {
                if d.workspace_id.is_empty() {
                    return;
                }
                self.drop_workspace(&d.workspace_id, cx);
                self.clear_workspace_agents_running(&d.workspace_id);
                self.schedule_briefing_refresh(cx);
            }
            AppEvent::WorkspaceRemoved(d) => {
                if d.workspace_id.is_empty() {
                    return;
                }
                self.prune_workspace_client_state(&d.workspace_id, cx);
                self.clear_workspace_agents_running(&d.workspace_id);
                self.schedule_briefing_refresh(cx);
                cx.notify();
            }
            AppEvent::AgentUpdated(d) => {
                let app = d.surface == "app"
                    || (d.workspace_id.is_empty() && d.agent_id.starts_with("app-"));
                if d.workspace_id.is_empty() && !app {
                    return;
                }
                if d.status == "idle" && d.workspace_id == self.selected_workspace_id {
                    let id = d.workspace_id.clone();
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(SAVE_LOOK).await;
                        let _ = this.update(cx, |s, cx| s.refresh_save(&id, cx));
                    })
                    .detach();
                }
                let bucket = if app {
                    APP_AGENTS_BUCKET
                } else {
                    &d.workspace_id
                };
                self.set_agent_running(bucket, &d.agent_id, is_agent_running_status(&d.status));
                if !app {
                    self.schedule_briefing_refresh(cx);
                }
                self.changed(Topics::AGENTS, cx);
            }
            AppEvent::ResourceUpdated(r) => {
                self.note_git_warning(&r.git_warning, cx);
                if self.resource.as_ref() != Some(&r) {
                    self.resource = Some(r);
                    self.changed(Topics::RESOURCE, cx);
                }
            }
            AppEvent::NotificationOpen(target) => self.open_notification(&target, cx),
            AppEvent::InboxUpdated(_) => {
                self.reload_inbox(cx);
                let services = self.services.clone();
                cx.spawn(async move |this, cx| {
                    if let Ok(att) = services.workspaces.attention_counts().await {
                        let _ = this.update(cx, |s, cx| {
                            s.apply_attention(att);
                            s.changed(Topics::ATTENTION, cx);
                        });
                    }
                })
                .detach();
                self.schedule_briefing_refresh(cx);
            }
            AppEvent::AttentionUpdated(d) => {
                let AttentionUpdated { counts, .. } = d;
                self.apply_attention(AttentionCounts {
                    by_workspace: Some(counts.by_workspace.unwrap_or_default()),
                    by_project: Some(counts.by_project.unwrap_or_default()),
                    ..counts
                });
                self.schedule_briefing_refresh(cx);
                self.changed(Topics::ATTENTION, cx);
            }
            AppEvent::PrUpdated(d) => self.apply_pr_updated(std::sync::Arc::unwrap_or_clone(d), cx),
            AppEvent::PrsSynced(d) => self.merge_project_prs_sync(
                d.prs
                    .map(std::sync::Arc::unwrap_or_clone)
                    .unwrap_or_default(),
                cx,
            ),
            AppEvent::PrRemoved(d) => {
                if d.pr_id.is_empty() {
                    return;
                }
                self.prs.retain(|p| p.id != d.pr_id);
                self.bump_pr(&d.pr_id);
                self.changed(Topics::PRS, cx);
            }
            AppEvent::PermissionRequested(d) => {
                if d.id.is_empty() {
                    return;
                }
                let loop_surface = d.surface == "loop";
                if !self.permission_requests.iter().any(|r| r.id == d.id) {
                    self.permission_requests.push(d);
                }
                if loop_surface {
                    self.reload_inbox(cx);
                }
                self.schedule_briefing_refresh(cx);
                cx.notify();
            }
            AppEvent::PermissionResolved(d) => {
                if d.id.is_empty() {
                    return;
                }
                self.permission_requests.retain(|r| r.id != d.id);
                self.reload_inbox(cx);
                self.schedule_briefing_refresh(cx);
                cx.notify();
            }
            AppEvent::QuestionAsked(d) => {
                if d.question.id.is_empty() {
                    return;
                }
                if !self.user_questions.iter().any(|q| q.id == d.question.id) {
                    self.user_questions.push(d.question);
                }
                self.reload_inbox(cx);
                self.schedule_briefing_refresh(cx);
                cx.notify();
            }
            AppEvent::QuestionAnswered(d) => {
                if d.id.is_empty() {
                    return;
                }
                self.user_questions.retain(|q| q.id != d.id);
                self.reload_inbox(cx);
                self.schedule_briefing_refresh(cx);
                cx.notify();
            }
            AppEvent::EscalationRaised(d) => {
                if d.workspace_id.is_empty() {
                    return;
                }
                if let Some(w) = self.workspaces.iter_mut().find(|w| w.id == d.workspace_id) {
                    w.group = Group::Needs;
                    w.state = WorkspaceState::Escalated;
                    w.status_label = "Needs you".into();
                    w.phase = "asking a question".into();
                }
                self.reload_inbox(cx);
                self.schedule_briefing_refresh(cx);
                cx.notify();
            }
            AppEvent::EscalationResolved(d) => {
                if d.workspace_id.is_empty() {
                    return;
                }
                if d.open != Some(true)
                    && let Some(w) = self.workspaces.iter_mut().find(|w| w.id == d.workspace_id)
                {
                    let escalated = w.state.as_str() == "escalated";
                    w.group = Group::Active;
                    if escalated {
                        w.state = WorkspaceState::Coding;
                        w.status_label = "Working".into();
                        w.phase = "resuming".into();
                    }
                }
                self.reload_inbox(cx);
                self.schedule_briefing_refresh(cx);
                cx.notify();
            }
            AppEvent::AppFocused(d) => cx.emit(ShellEvent::AppFocused(d.workspace_id)),
            AppEvent::BundlesChanged => self.dispatch_menu_action("reload-bundles", cx),
            AppEvent::ProviderUsage(snapshot) => {
                let connected_cursor = snapshot.providers.as_ref().is_some_and(|ps| {
                    ps.iter()
                        .any(|p| p.id == "cursor" && p.source_id == "cursor_connect")
                });
                let changed = self.provider_usage.as_ref() != Some(&snapshot);
                self.provider_usage = Some(snapshot);
                let has_key = self
                    .settings
                    .as_ref()
                    .is_some_and(|s| !s.cursor_api_key.is_empty());
                if connected_cursor && !has_key {
                    let services = self.services.clone();
                    cx.spawn(async move |this, cx| {
                        if let Ok(s) = services.settings.get_settings().await {
                            let _ = this.update(cx, |st, cx| st.set_settings(s, cx));
                        }
                    })
                    .detach();
                }
                if changed {
                    self.changed(Topics::USAGE, cx);
                }
            }
            AppEvent::FindingsUpdated(_) | AppEvent::BriefingUpdated(_) => {
                self.schedule_briefing_refresh(cx)
            }
            AppEvent::SettingsUpdated => {
                let services = self.services.clone();
                cx.spawn(async move |this, cx| {
                    if let Ok(s) = services.settings.get_settings().await {
                        let _ = this.update(cx, |st, cx| st.set_settings(s, cx));
                    }
                })
                .detach();
            }
            AppEvent::MachinesChanged(m) => self.machines_changed(&m, cx),
            AppEvent::SystemTheme(dark) => self.set_native_dark(dark, cx),
            AppEvent::AppOpen(res) => self.apply_open_path_result(res, cx),
            AppEvent::MenuAction(action) => self.dispatch_menu_action(action, cx),
            AppEvent::Term(e) => self.on_term_event(&e, cx),
            _ => {}
        }
    }

    fn apply_workspace_updated(&mut self, d: WorkspaceUpdated, cx: &mut Context<Self>) {
        if !d.workspace_id.is_empty()
            && let Some(diff) = d.diff
        {
            self.live_diff.insert(d.workspace_id.clone(), diff);
        }
        // An engine-created row (fan-out child, scheduled prompt) has no client create path:
        // fetch it once so it appears without a reload. A chats change can come with a
        // policy change, which the event does not carry: fetch that too.
        if !d.workspace_id.is_empty()
            && (d.chats_changed || self.workspace(&d.workspace_id).is_none())
        {
            if self.fetching_workspace.contains(&d.workspace_id) {
                self.refetch_workspace.insert(d.workspace_id.clone());
            } else {
                self.fetch_workspace(d.workspace_id.clone(), cx);
            }
        }
        if let Some(w) = self.workspaces.iter_mut().find(|w| w.id == d.workspace_id) {
            macro_rules! take {
                ($($f:ident),*) => { $( if let Some(v) = d.$f.clone() { w.$f = v; } )* };
            }
            take!(
                state,
                phase,
                iteration,
                archived,
                group,
                status_label,
                progress,
                goal,
                short,
                definition_of_done,
                branch,
                base_branch,
                diff,
                behind_base,
                worktree_path,
                port,
                last_error,
                host_pr_id,
                loop_chat_code,
                schedule_id
            );
            if let Some(c) = d.convergence.clone() {
                w.convergence = Some(c);
            }
            if let Some(p) = d.plan.clone() {
                w.plan = Some(p);
            }
        }
        self.schedule_briefing_refresh(cx);
        if !d.workspace_id.is_empty()
            && let Some(code) = d.focus_chat_code.as_ref().filter(|c| !c.is_empty())
        {
            self.pending_chat_focus = Some(crate::state::ChatRef {
                workspace_id: d.workspace_id.clone(),
                code: code.clone(),
            });
            cx.notify();
        } else {
            self.changed(Topics::WORKSPACES, cx);
        }
    }

    /// `notification.open`: mark the target's inbox rows read and route to it.
    pub fn open_notification(&mut self, target: &str, cx: &mut Context<Self>) {
        let unread: Vec<String> = self
            .inbox
            .iter()
            .filter(|i| i.target == target && i.unread)
            .map(|i| i.id.clone())
            .collect();
        for id in unread {
            let services = self.services.clone();
            cx.background_spawn(async move {
                let _ = services.inbox.mark_inbox_read(&id).await;
            })
            .detach();
        }
        for i in self.inbox.iter_mut().filter(|i| i.target == target) {
            i.unread = false;
        }
        self.route_target(target, cx);
        cx.notify();
    }

    /// `applyOpenPathResult`: fold an `OpenPath` result in and open its workspace.
    pub fn apply_open_path_result(&mut self, res: OpenPathResult, cx: &mut Context<Self>) {
        if let Some(p) = res.project.as_deref() {
            self.upsert_project(p.clone(), cx);
        }
        if let Some(w) = res.workspace.as_deref() {
            self.upsert_workspace(w.clone(), cx);
        }
        self.refresh_projects(cx).detach();
        let ws = res.workspace_id.clone();
        cx.emit(ShellEvent::PathOpened(Box::new(res.clone())));
        if ws.is_empty() {
            return;
        }
        let jump = if res.file.trim().is_empty() {
            res.reveal.trim()
        } else {
            res.file.trim()
        };
        if !jump.is_empty() {
            self.observatory_jump = Some(crate::state::ObsJump {
                path: jump.to_string(),
                workspace_id: ws.clone(),
                ..Default::default()
            });
        }
        self.open_workspace(&ws, false, cx);
    }

    /// A Finder drop landed on the window: allowlist it and publish `files.dropped`.
    pub fn files_dropped(&mut self, files: Vec<String>, cx: &mut Context<Self>) {
        if files.is_empty() {
            return;
        }
        if let Some(hook) = &self.drop_hook {
            hook(&files);
        }
        self.services.emit(AppEvent::FilesDropped(
            recur_services::events::FilesDropped {
                files,
                ..Default::default()
            },
        ));
        cx.notify();
    }
}

/// `markRemoved`: archived, no worktree, no port.
/// `finishRemove`: archive one hidden workspace; on failure reload the list (keeping the rows
/// still `pending` hidden) or restore the original.
async fn finish_remove(
    this: &WeakEntity<AppState>,
    services: &recur_services::Services,
    id: &str,
    original: Option<Workspace>,
    silent: bool,
    pending: &[String],
    cx: &mut AsyncApp,
) -> bool {
    // One whose box is gone is only a row here, and its saves.
    let row_only = this.read_with(cx, |s, _| {
        s.sandbox(id).map(|b| b.state).filter(|state| {
            s.sandbox(id).is_some_and(|b| b.deleted)
                || matches!(
                    state,
                    SandboxState::Lost | SandboxState::Failed | SandboxState::Starting
                )
        })
    });
    if let Ok(Some(state)) = row_only {
        let action = match state {
            SandboxState::Failed | SandboxState::Starting => SandboxAction::Cancel,
            _ => SandboxAction::Remove,
        };
        let done = services.manager.sandbox_action(id, action);
        let done = call(cx, done, "Remove failed").await.is_some();
        let _ = this.update(cx, |s, cx| match done {
            true => {
                s.prune_workspace_client_state(id, cx);
                if !silent {
                    toast(ToastKind::Success, "Workspace removed", cx);
                }
            }
            false => s.reload_sandbox_rows(cx),
        });
        return done;
    }
    if let Some(removed) = call(
        cx,
        services.workspaces.remove_workspace(id),
        "Remove failed",
    )
    .await
    {
        let _ = this.update(cx, |s, cx| {
            s.replace_workspace(removed, cx);
            s.prune_workspace_client_state(id, cx);
            if !silent {
                toast(ToastKind::Success, "Workspace removed", cx);
            }
        });
        return true;
    }
    match services.workspaces.list_workspaces().await {
        Ok(list) => {
            let list = list
                .into_iter()
                .map(|w| {
                    if pending.contains(&w.id) {
                        mark_removed(&w)
                    } else {
                        w
                    }
                })
                .collect();
            let _ = this.update(cx, |s, cx| s.set_workspaces_from_list(list, cx));
        }
        Err(_) => {
            if let Some(original) = original {
                let _ = this.update(cx, |s, cx| s.upsert_workspace(original, cx));
            }
        }
    }
    false
}

fn mark_removed(w: &Workspace) -> Workspace {
    Workspace {
        archived: true,
        worktree_path: String::new(),
        port: 0,
        ..w.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every view reads the store: a PR sweep that brings back what it has must not wake them.
    #[gpui::test]
    async fn a_pr_sweep_that_changes_nothing_does_not_notify(cx: &mut gpui::TestAppContext) {
        let fake = recur_services::fake::Fake::fresh(Default::default());
        let state = cx
            .update(|cx| AppState::install(fake.services(), crate::LocalStorage::in_memory(), cx));
        let pr = |id: &str, title: &str| Pr {
            id: id.into(),
            title: title.into(),
            ..Default::default()
        };
        state.update(cx, |s, cx| s.set_prs_from_sync(vec![pr("a", "A")], cx));
        let notified = std::rc::Rc::new(std::cell::Cell::new(0));
        let n = notified.clone();
        let _sub = cx.update(|cx| {
            crate::observe_state_app(
                &state,
                crate::Topics::ALL,
                move |_, _| n.set(n.get() + 1),
                cx,
            )
        });
        state.update(cx, |s, cx| {
            s.set_prs_from_sync(vec![pr("a", "A")], cx);
            s.merge_project_prs_sync(vec![pr("a", "A")], cx);
        });
        cx.run_until_parked();
        assert_eq!(notified.get(), 0);
        state.update(cx, |s, cx| {
            s.merge_project_prs_sync(vec![pr("a", "A2")], cx)
        });
        cx.run_until_parked();
        assert_eq!(notified.get(), 1);
    }

    #[test]
    fn strips_tags() {
        assert_eq!(strip_tags("<b>Coder</b> wrote <i>x</i>"), "Coder wrote x");
    }

    #[test]
    fn agent_ids() {
        assert!(is_agent_running_status("directing"));
        assert!(!is_agent_running_status("idle"));
        assert_eq!(app_chat_agent_id(""), "app-APP");
        assert_eq!(app_chat_agent_id("AP2"), "app-AP2");
    }

    #[test]
    fn synced_prs_keep_loaded_detail() {
        let prev = Pr {
            id: "1".into(),
            workspace_id: "ws".into(),
            comments: Some(vec![]),
            ..Pr::default()
        };
        let p = merge_synced_pr(
            &prev,
            Pr {
                id: "1".into(),
                title: "fresh".into(),
                ..Pr::default()
            },
        );
        assert_eq!(p.workspace_id, "ws");
        assert_eq!(p.title, "fresh");
        assert!(p.comments.is_some());
    }
}
