//! Children of Agent chats: Recur's subagents. A chat child is a workspace with
//! a parent and no parent steps (loop fan-out children carry steps and merge
//! through their parent's board). When a chat child settles, the parent tab
//! gets one turn carrying its report and decides: merge_child, archive_child,
//! or keep reading it. `fan_out.outcome` on the child row is the lifecycle
//! marker the card is rebuilt from: "" running, settled, merged, closed;
//! report-pending is an internal delivery marker.

use std::sync::Arc;
use std::time::{Duration, Instant};

use recur_agent::UserImage;
use recur_agent::attach::{DISPLAY_HIDDEN_SENTINEL, sanitize_attachment_id};
use recur_bundles::PromptAction;
use recur_domain::{
    CHAT_MODE_AGENT, CHAT_MODE_LOOP, ChatAttachment, ChildFanOut, FEED_CARD_FAN_OUT, FeedItem,
    Group, Workspace, WorkspaceState, finding_loc, normalize_chat_mode,
};
use tokio_util::sync::CancellationToken;

use crate::Engine;
use crate::app_chat::{APP_CHAT_ATTACHMENTS_ID, APP_REPORT_ARMED, app_report_tab};
use crate::bus::{EngineEvent, WorkspaceHoisted};
use crate::chatlife::ChatTurn;
use crate::codes::{PAIR_AGENT_CODE, chat_turn_key, is_chat_child, is_pair_chat_code};
use crate::composer::ExpandOpts;
use crate::composer::skills::wrap_activated_skills;
use crate::loops::fanout::{FanOutChild, FanOutWave};
use crate::publish::status_label;
use crate::text::{html_escape, truncate};
use crate::turn::finalize::CHAT_STOPPED_REPLY;
use crate::view::prompts::{
    PromptTabPick, PromptTabQuery, parse_committed_prompt_line, pick_prompt_tab, prompt_takes_args,
};

pub const CHILD_OUTCOME_SETTLED: &str = "settled";
pub const CHILD_OUTCOME_MERGED: &str = "merged";
pub const CHILD_OUTCOME_CLOSED: &str = "closed";
pub const CHILD_OUTCOME_REPORT_PENDING: &str = "report-pending";
pub const CHILD_REPLY_MAX: usize = 4000;
pub const CHILD_NOTICE_REPLY_MAX: usize = 1200;
pub const CHILD_DIFF_MAX: usize = 12000;
pub const PARENT_STEER_PREFIX: &str = "Parent workspace sent this while you were working. Treat it as additional instruction and continue:\n\n";
pub const APP_STEER_PREFIX: &str = "The human sent this through Ask Recur while you were working. Treat it as additional instruction and continue:\n\n";

enum Delivered {
    Steered,
    LoopSteered,
    Started,
    Busy,
}

/// The parent tab a chat child reports to.
pub fn child_chat(w: &Workspace) -> String {
    match &w.fan_out {
        Some(f) if !f.chat.trim().is_empty() => f.chat.clone(),
        _ => PAIR_AGENT_CODE.into(),
    }
}

/// The child's create failed (it may have no worktree).
pub fn child_create_failed(w: &Workspace) -> bool {
    w.state == WorkspaceState::Failed || w.phase == "failed" || !w.last_error.trim().is_empty()
}

/// The child's lifecycle is past reporting (settled, merged, closed, …).
pub fn chat_child_outcome_done(w: &Workspace) -> bool {
    match &w.fan_out {
        Some(f) => !f.outcome.is_empty() && f.outcome != CHILD_OUTCOME_REPORT_PENDING,
        None => false,
    }
}

/// The notice turn's display: the hidden marker (never steers, runs as its
/// own turn) and the label the transcript renders as a Subagent row.
pub fn child_notice_display(child: &Workspace) -> String {
    format!(
        "{DISPLAY_HIDDEN_SENTINEL}{} finished ({})",
        child.goal, child.id
    )
}

/// The child's state as the parent's report reads it.
pub fn describe_child_state(w: &Workspace) -> String {
    if matches!(w.state, WorkspaceState::Failed | WorkspaceState::Stopped) {
        return w.state.as_str().to_owned();
    }
    match w.fan_out.as_ref().map(|f| f.outcome.as_str()) {
        Some(CHILD_OUTCOME_MERGED) => "been merged".into(),
        Some(CHILD_OUTCOME_CLOSED) => "been closed".into(),
        _ => "finished".into(),
    }
}

/// A chat-child live agent status (matches the sidebar/composer busy set).
pub fn is_live_agent_status(status: &str) -> bool {
    matches!(status, "working" | "directing" | "planning")
}

async fn until<T>(deadline: Instant, f: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::time::timeout_at(deadline.into(), f).await.ok()
}

/// Stdout of a git run in `dir` whatever its exit status (`git diff
/// --no-index` exits 1 when the files differ).
async fn git_stdout(dir: &str, args: &[&str], deadline: Instant) -> Vec<u8> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match until(deadline, cmd.output()).await {
        Some(Ok(out)) => out.stdout,
        _ => Vec::new(),
    }
}

/// The worktree's uncommitted changes: tracked edits (`git diff HEAD`) plus
/// each untracked file diffed against /dev/null, without touching the index
/// (merge_child stages them later).
pub async fn child_uncommitted_diff(worktree: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut b = String::new();
    if let Some(Ok(out)) = until(
        deadline,
        recur_git::command(["-C", worktree, "diff", "HEAD"]).output(),
    )
    .await
    {
        b.push_str(&String::from_utf8_lossy(&out));
    }
    let st = until(deadline, recur_git::status_map(worktree))
        .await
        .flatten()
        .unwrap_or_default();
    let mut untracked: Vec<&String> = st
        .iter()
        .filter(|(_, l)| l.as_str() == "u")
        .map(|(p, _)| p)
        .collect();
    untracked.sort();
    for p in untracked {
        let out = git_stdout(
            worktree,
            &["diff", "--no-index", "--", "/dev/null", p],
            deadline,
        )
        .await;
        b.push_str(&String::from_utf8_lossy(&out));
    }
    b.trim().to_owned()
}

impl Engine {
    /// A child of `parent_id`, archived rows included.
    pub fn chat_child(&self, parent_id: &str, child_id: &str) -> Option<Workspace> {
        self.store
            .workspace(child_id)
            .filter(|c| c.parent_id == parent_id && is_chat_child(c))
    }

    /// A chat child never leaves its creation state on plain turns, so
    /// settled means: no walk, no live or resuming turn, no live agent, no
    /// parked question, and the launch's first turn finished. A child that
    /// engaged a loop defers to the loop rule.
    pub fn child_settled_for_chat(&self, child_id: &str) -> bool {
        let Some(ws) = self.store.workspace(child_id) else {
            return true;
        };
        if self.running_loop_by_id(child_id).is_some()
            || self.workspace_has_live_chat(child_id)
            || self.chat_resuming(child_id)
            || ws.scheduled_prompt_pending
            || self.ask_user_workspace_busy(child_id)
        {
            return false;
        }
        if self
            .store
            .agents(child_id)
            .iter()
            .any(|a| is_live_agent_status(&a.status))
        {
            return false;
        }
        if !ws.loop_chat_code.trim().is_empty() {
            return self.child_settled(child_id);
        }
        !matches!(
            ws.state,
            WorkspaceState::Planning
                | WorkspaceState::Coding
                | WorkspaceState::Reviewing
                | WorkspaceState::Verifying
        )
    }

    pub(crate) fn chat_child_ready_to_report(&self, child: &Workspace) -> bool {
        if chat_child_outcome_done(child) || !self.child_settled_for_chat(&child.id) {
            return false;
        }
        !child.worktree_path.is_empty() || child_create_failed(child)
    }

    /// Reports the child to its parent tab once it settles; one watcher per
    /// child.
    pub(crate) fn spawn_chat_child_watcher(&self, parent_id: &str, child_id: &str) {
        let (eng, p, c) = (self.arc(), parent_id.to_owned(), child_id.to_owned());
        tokio::spawn(async move { eng.watch_chat_child(&p, &c).await });
    }

    pub(crate) async fn watch_chat_child(&self, parent_id: &str, child_id: &str) {
        if !self.chat_child_watchers.lock().insert(child_id.to_owned()) {
            return;
        }
        loop {
            if self.is_shutting_down() {
                break;
            }
            let child = self.chat_child(parent_id, child_id);
            let Some(child) = child.filter(|c| !c.archived && c.released.is_none()) else {
                break;
            };
            if self.chat_child_ready_to_report(&child) && self.report_child(parent_id, &child).await
            {
                // The report turn may have messaged the child into a new
                // turn: keep watching for its next report.
                match self.chat_child(parent_id, child_id) {
                    Some(c) if !chat_child_outcome_done(&c) => {}
                    _ => break,
                }
            }
            tokio::time::sleep(self.fan_out_poll()).await;
        }
        self.chat_child_watchers.lock().remove(child_id);
    }

    /// Restarts the watchers a restart dropped. A report that was pending
    /// when the app died but whose notice is already on the parent tab is
    /// marked settled, not resent (AutoResume replays the parent's turn).
    pub(crate) async fn rearm_chat_children(&self) {
        for w in self.store.workspaces() {
            if w.archived
                || w.released.is_some()
                || !is_chat_child(&w)
                || chat_child_outcome_done(&w)
            {
                continue;
            }
            let pending = w
                .fan_out
                .as_ref()
                .is_some_and(|f| f.outcome == CHILD_OUTCOME_REPORT_PENDING);
            if pending
                && self
                    .notice_delivered(&w.parent_id, &child_chat(&w), &w)
                    .await
            {
                self.mark_child_reported(&w.parent_id, &w.id, None);
                continue;
            }
            if self
                .store
                .workspace(&w.parent_id)
                .is_some_and(|p| !p.archived)
            {
                self.spawn_chat_child_watcher(&w.parent_id, &w.id);
            }
        }
    }

    /// Re-watches a reported child that starts a new turn (a retry, a
    /// follow-up), so its parent gets another report. Called once the turn
    /// is live.
    pub(crate) fn reopen_chat_child(&self, child_id: &str) {
        if self
            .store
            .workspace(child_id)
            .is_some_and(|w| app_report_tab(&w).is_some())
        {
            self.reopen_app_report(child_id);
            return;
        }
        let mut reopened = false;
        let updated = self.store.update_workspace(child_id, |w| {
            let reportable = !w.archived && is_chat_child(w);
            if let Some(f) = w.fan_out.as_mut().filter(|_| reportable)
                && (f.outcome == CHILD_OUTCOME_SETTLED
                    || f.outcome == CHILD_OUTCOME_REPORT_PENDING
                    || f.outcome.starts_with("conflict: "))
            {
                f.outcome.clear();
                f.note.clear();
                reopened = true;
            }
        });
        let Some(updated) = updated.filter(|_| reopened) else {
            return;
        };
        if self
            .store
            .workspace(&updated.parent_id)
            .is_none_or(|p| p.archived)
        {
            return;
        }
        self.emit_child_card(&updated.parent_id, &updated);
        self.spawn_chat_child_watcher(&updated.parent_id, child_id);
    }

    /// Stamps the lifecycle marker and refreshes the card.
    pub fn set_chat_child_outcome(
        &self,
        parent_id: &str,
        child_id: &str,
        outcome: &str,
        note: &str,
    ) {
        let updated = self.store.update_workspace(child_id, |w| {
            let f = w.fan_out.get_or_insert_with(ChildFanOut::default);
            f.outcome = outcome.to_owned();
            f.note = note.to_owned();
        });
        if let Some(u) = updated
            && outcome != CHILD_OUTCOME_REPORT_PENDING
        {
            self.emit_child_card(parent_id, &u);
        }
    }

    /// A removed chat child reports closed to its parent unless it already
    /// merged or closed.
    pub(crate) fn close_chat_child_on_remove(&self, l: &Workspace) {
        if !is_chat_child(l) {
            return;
        }
        let out = l.fan_out.as_ref().map(|f| f.outcome.as_str()).unwrap_or("");
        if out == CHILD_OUTCOME_MERGED || out == CHILD_OUTCOME_CLOSED {
            return;
        }
        self.set_chat_child_outcome(&l.parent_id, &l.id, CHILD_OUTCOME_CLOSED, "");
    }

    /// The subagent wave for a child the parent tab creates now: siblings
    /// created by one live parent turn share a wave (and a card); a new turn
    /// opens the next, numbered from the parent's `fan_out_waves`.
    pub(crate) fn chat_child_wave(&self, parent_id: &str, code: &str) -> i64 {
        let turn = self.live_chat_turn(parent_id, code);
        if let Some(t) = &turn
            && let Some(w) = self.child_waves.lock().get(&turn_key(t))
        {
            return *w;
        }
        let mut wave = 0;
        self.store.update_workspace(parent_id, |w| {
            w.fan_out_waves += 1;
            wave = w.fan_out_waves;
        });
        if let Some(t) = &turn {
            self.child_waves.lock().insert(turn_key(t), wave);
        }
        wave
    }

    /// Forgets the wave a finished parent turn was creating.
    pub(crate) fn forget_child_wave(&self, turn: &Arc<ChatTurn>) {
        self.child_waves.lock().remove(&turn_key(turn));
    }

    /// (Re)publishes the child's wave card on the parent feed under a stable
    /// id: one row per sibling of the same parent turn, no step chips;
    /// archived siblings stay on the card.
    pub fn emit_child_card(&self, parent_id: &str, child: &Workspace) {
        let wave = child.fan_out.as_ref().map_or(0, |f| f.wave);
        let chat = child_chat(child);
        let mut rows = Vec::new();
        let mut done = true;
        for c in self.store.workspaces() {
            let Some(f) = c.fan_out.as_ref() else {
                continue;
            };
            if c.parent_id != parent_id
                || !is_chat_child(&c)
                || f.wave != wave
                || child_chat(&c) != chat
            {
                continue;
            }
            if f.outcome != CHILD_OUTCOME_MERGED && f.outcome != CHILD_OUTCOME_CLOSED {
                done = false;
            }
            rows.push(FanOutChild {
                id: c.id.clone(),
                title: c.goal.clone(),
                steps: Vec::new(),
                mode: f.mode.clone(),
                state: f.outcome.clone(),
                note: f.note.clone(),
            });
        }
        if rows.is_empty() {
            return;
        }
        let title = if rows.len() > 1 {
            "Subagents"
        } else {
            "Subagent"
        };
        let mut text = format!("{title}: {} child workspace(s): ", rows.len());
        for (i, r) in rows.iter().enumerate() {
            if i > 0 {
                text.push_str(" · ");
            }
            let state = if r.state.is_empty() {
                "running"
            } else {
                &r.state
            };
            text.push_str(&format!(
                "{} ({})",
                html_escape(&r.title),
                html_escape(state)
            ));
        }
        let Ok(data) = serde_json::to_string(&FanOutWave {
            wave,
            title: title.into(),
            after: Vec::new(),
            children: rows,
            done,
        }) else {
            return;
        };
        self.emit_workspace_card(
            parent_id,
            FeedItem {
                id: format!("fanout-{parent_id}-c{wave}-{chat}"),
                agent_code: "MA".into(),
                name: "Recur".into(),
                text,
                chat_code: chat,
                card: FEED_CARD_FAN_OUT.into(),
                data,
                ..FeedItem::default()
            },
        );
    }

    /// Sends one turn to the parent tab that created the child. The input
    /// is agent-to-agent (hidden bubble); the reply and the card are what
    /// the human sees. Delivery is the notice persisted on the parent tab,
    /// not the reply text (empty for a parked ask_user, "Stopped by user"
    /// on Stop). A send the engine refused persists nothing and is retried.
    pub(crate) async fn report_child(&self, parent_id: &str, child: &Workspace) -> bool {
        self.set_chat_child_outcome(parent_id, &child.id, CHILD_OUTCOME_REPORT_PENDING, "");
        let chat = child_chat(child);
        let before = self.notice_count(parent_id, &chat, child).await;
        let (model, flags, mode) = self.workspace_chat_selection(parent_id, &chat);
        let notice = self.child_notice(parent_id, child).await;
        let reply = self
            .send_workspace_message(
                parent_id,
                &chat,
                &notice,
                &model,
                Some(&flags),
                &[],
                &mode,
                &child_notice_display(child),
            )
            .await;
        if self.notice_count(parent_id, &chat, child).await > before {
            self.mark_child_reported(parent_id, &child.id, None);
            return true;
        }
        if reply == CHAT_STOPPED_REPLY {
            // Stop while the notice queued behind a live turn: honor it, no
            // automatic retry. The card row carries the explanation (plain
            // feed lines do not render on Agent tabs).
            self.mark_child_reported(
                parent_id,
                &child.id,
                Some(&format!(
                    "report cancelled by Stop: ask this chat to read_child {}",
                    child.id
                )),
            );
            return true;
        }
        false
    }

    pub(crate) async fn notice_delivered(
        &self,
        parent_id: &str,
        chat: &str,
        child: &Workspace,
    ) -> bool {
        self.notice_count(parent_id, chat, child).await > 0
    }

    /// The child's notices on the parent tab (a reopened child reports again
    /// under the same display text).
    pub(crate) async fn notice_count(
        &self,
        parent_id: &str,
        chat: &str,
        child: &Workspace,
    ) -> usize {
        let want = child_notice_display(child);
        let want = want.trim();
        self.workspace_chat_items(parent_id, chat)
            .await
            .iter()
            .filter(|it| it.role == "user" && it.kind == "text" && it.text.trim() == want)
            .count()
    }

    /// Moves report-pending to settled. The parent's report turn may
    /// already have merged, closed or conflicted the child; those stand.
    pub(crate) fn mark_child_reported(&self, parent_id: &str, child_id: &str, note: Option<&str>) {
        let updated = self.store.update_workspace(child_id, |w| {
            if let Some(f) = w.fan_out.as_mut()
                && f.outcome == CHILD_OUTCOME_REPORT_PENDING
            {
                f.outcome = CHILD_OUTCOME_SETTLED.into();
                if let Some(n) = note {
                    f.note = n.to_owned();
                }
            }
        });
        if let Some(u) = updated
            && u.fan_out
                .as_ref()
                .is_some_and(|f| f.outcome == CHILD_OUTCOME_SETTLED)
        {
            self.emit_child_card(parent_id, &u);
        }
    }

    /// The short re-engage turn: state, the capped reply, committed file
    /// count and the verbs; read_child has the rest.
    async fn child_notice(&self, parent_id: &str, child: &Workspace) -> String {
        let mut b = format!(
            "Subagent {} ({:?}) has {}.",
            child.id,
            child.goal,
            describe_child_state(child)
        );
        let err = child.last_error.trim();
        if !err.is_empty() {
            b.push_str(&format!(" Create failed: {err}."));
        }
        let (paths, _) = self.child_changed_diff(parent_id, child).await;
        if paths.is_empty() {
            b.push_str(" It committed no files.");
        } else {
            b.push_str(&format!(
                " It committed {} file(s) on branch {}.",
                paths.len(),
                child.branch
            ));
        }
        let dirty = self.child_dirty_paths(child).await.len();
        if dirty > 0 {
            b.push_str(&format!(
                " It has {dirty} uncommitted file(s) that merge_child will commit."
            ));
        }
        let reply = self.store.last_assistant_text(&child.id);
        let reply = reply.trim();
        if !reply.is_empty() {
            b.push_str(&format!(
                "\n\nIts reply:\n{}",
                truncate(reply, CHILD_NOTICE_REPLY_MAX)
            ));
        }
        let id = &child.id;
        b.push_str(&format!(
            "\n\nread_child {id} for the full report and diff; merge_child {id} to land its commits here; archive_child {id} to close it without merging. Each subagent reports in its own turn; do not assume another child is still running: its report arrives when it finishes."
        ));
        b
    }

    /// The child's committed changes against the parent branch; empty for
    /// archived children (the worktree is gone).
    async fn child_changed_diff(
        &self,
        parent_id: &str,
        child: &Workspace,
    ) -> (Vec<String>, String) {
        let Some(parent) = self.store.workspace(parent_id) else {
            return Default::default();
        };
        self.changed_diff_vs(child, &parent.project_id, &parent.branch)
            .await
    }

    /// The workspace's committed changes against `branch` of `project_id`;
    /// empty for archived workspaces (the worktree is gone).
    pub(crate) async fn changed_diff_vs(
        &self,
        ws: &Workspace,
        project_id: &str,
        branch: &str,
    ) -> (Vec<String>, String) {
        if ws.worktree_path.is_empty() || ws.archived {
            return Default::default();
        }
        let Some(proj) = self.store.project(project_id) else {
            return Default::default();
        };
        tokio::time::timeout(
            Duration::from_secs(30),
            self.git_manager(&proj.repo_path)
                .changed_diff(&ws.worktree_path, branch),
        )
        .await
        .unwrap_or_default()
    }

    async fn child_dirty_paths(&self, child: &Workspace) -> Vec<String> {
        if child.worktree_path.is_empty() || child.archived {
            return Vec::new();
        }
        let st = tokio::time::timeout(
            Duration::from_secs(15),
            recur_git::status_map(&child.worktree_path),
        )
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
        let mut paths: Vec<String> = st.into_keys().collect();
        paths.sort();
        paths
    }

    /// The read_child body: state, final reply, handoff, plan, findings,
    /// changes against the parent branch (with the diff when `with_diff`)
    /// and artifacts, then the verbs that act on the child.
    pub(crate) async fn child_report(
        &self,
        parent_id: &str,
        child: &Workspace,
        with_diff: bool,
    ) -> String {
        let mut b = String::new();
        let running = !child.archived && !self.child_settled_for_chat(&child.id);
        if running {
            b.push_str(&format!(
                "Subagent {} ({:?}, branch {}) is STILL RUNNING. What follows is a partial snapshot; its commits and reply are not final. You will get a turn here with its report when it finishes: do not wait, poll, merge, or archive it now.\n\n",
                child.id,
                child.goal,
                child.branch
            ));
        } else {
            b.push_str(&format!(
                "Subagent {} ({:?}, branch {}) has {}",
                child.id,
                child.goal,
                child.branch,
                describe_child_state(child)
            ));
            if child.archived {
                b.push_str("; it is archived");
            }
            b.push_str(".\n\n");
        }
        let base = self
            .store
            .workspace(parent_id)
            .map(|p| (p.project_id, p.branch));
        self.push_workspace_report(&mut b, child, base, with_diff)
            .await;
        if !child.archived && !running {
            let id = &child.id;
            b.push_str(&format!(
                "You can: read_child {id} (full diff), read_artifact with workspace_id={id}, merge_child {id} to land its commits in this worktree, or archive_child {id} to close it without merging."
            ));
        }
        b
    }

    /// The report body shared by read_child and read_workspace: error, final
    /// reply, handoff, plan, findings, changes against `base` (project id,
    /// branch; the diff when `with_diff`) and artifacts.
    pub(crate) async fn push_workspace_report(
        &self,
        b: &mut String,
        ws: &Workspace,
        base: Option<(String, String)>,
        with_diff: bool,
    ) {
        let err = ws.last_error.trim();
        if !err.is_empty() {
            b.push_str(&format!("Error: {err}\n\n"));
        }
        let reply = self.store.last_assistant_text(&ws.id);
        let reply = reply.trim();
        if !reply.is_empty() {
            b.push_str(&format!(
                "Final reply:\n{}\n\n",
                truncate(reply, CHILD_REPLY_MAX)
            ));
        }
        let h = ws.handoff.trim();
        if !h.is_empty() {
            b.push_str(&format!("Handoff notes: {h}\n\n"));
        }
        if let Some(plan) = &ws.plan {
            let t = plan.text();
            let t = t.trim();
            if !t.is_empty() {
                b.push_str(&format!("Plan:\n{}\n\n", truncate(t, CHILD_REPLY_MAX)));
            }
        }
        let findings = self.store.findings(&ws.id);
        if !findings.is_empty() {
            b.push_str("Findings:\n");
            for f in &findings {
                let mut loc = finding_loc(&f.file, f.line, f.end_line);
                if !loc.is_empty() {
                    loc.insert(0, ' ');
                }
                b.push_str(&format!(
                    "- [{}] {}{loc}: {}\n",
                    f.status,
                    f.severity.as_str(),
                    f.message
                ));
            }
            b.push('\n');
        }
        if let Some((project_id, branch)) = base
            && !ws.worktree_path.is_empty()
            && !ws.archived
        {
            let (paths, body) = self.changed_diff_vs(ws, &project_id, &branch).await;
            if paths.is_empty() {
                b.push_str(&format!("Committed changes vs {}: none.\n\n", branch));
            } else {
                b.push_str(&format!(
                    "Committed changes vs {} ({} file(s)): {}\n",
                    branch,
                    paths.len(),
                    paths.join(", ")
                ));
                if with_diff && !body.trim().is_empty() {
                    b.push_str(&format!(
                        "```diff\n{}\n```\n",
                        truncate(&body, CHILD_DIFF_MAX)
                    ));
                }
                b.push('\n');
            }
            let dirty = self.child_dirty_paths(ws).await;
            if !dirty.is_empty() {
                b.push_str(&format!(
                    "Uncommitted (staged/unstaged/untracked, {} file(s)): {}\n",
                    dirty.len(),
                    dirty.join(", ")
                ));
                if with_diff {
                    let out = child_uncommitted_diff(&ws.worktree_path).await;
                    if !out.is_empty() {
                        b.push_str(&format!(
                            "```diff\n{}\n```\n",
                            truncate(&out, CHILD_DIFF_MAX)
                        ));
                    }
                }
                b.push('\n');
            }
        }
        if let Ok(arts) = self.list_artifacts(&ws.id)
            && !arts.is_empty()
        {
            b.push_str("Artifacts:\n");
            for a in &arts {
                b.push_str(&format!("- {}: {} ({})\n", a.id, a.title, a.kind));
            }
            b.push('\n');
        }
    }

    /// The read_child tool.
    pub async fn read_child_from_chat(&self, parent_id: &str, child_id: &str) -> String {
        match self.chat_child(parent_id, child_id) {
            Some(child) => self.child_report(parent_id, &child, true).await,
            None => format!("read_child: {child_id} is not a child of this workspace"),
        }
    }

    /// The message_child tool: steers a running child (chat child or loop
    /// fan-out) mid-turn, or starts a new turn on a settled chat child so it
    /// reports again.
    pub async fn message_child_from_chat(
        &self,
        parent_id: &str,
        child_id: &str,
        message: &str,
    ) -> String {
        let message = message.trim();
        if message.is_empty() {
            return "message_child: message is required".into();
        }
        let Some(child) = self.store.workspace(child_id).filter(|c| {
            !parent_id.is_empty()
                && !c.parent_id.is_empty()
                && c.parent_id == parent_id
                && !c.archived
        }) else {
            return format!("message_child: {child_id} is not a child of this workspace");
        };
        let display = format!("From parent {parent_id}: {message}");
        match self
            .deliver_workspace_message(
                &child,
                message,
                &[],
                PARENT_STEER_PREFIX,
                &display,
                is_chat_child(&child),
            )
            .await
        {
            Delivered::Steered => "Steered the child mid-turn; the child accepted the message.".into(),
            Delivered::LoopSteered => {
                "Steered the child's running workflow; this call does not wait.".into()
            }
            Delivered::Started => "The child had finished, so this started a new turn on it; you get a new turn with its report when it finishes again.".into(),
            Delivered::Busy => format!(
                "message_child: {child_id} is still starting or already finished; wait, or read_child / merge_child / archive_child"
            ),
        }
    }

    /// The message_workspace tool (Ask Recur): message_child for any
    /// unarchived workspace. A `/slash` prompt action or an explicit `mode`
    /// starts a turn in the chat the dock would pick for it instead. A
    /// top-level workspace then reports back to `code` when it settles.
    pub async fn message_workspace_from_app(
        &self,
        code: &str,
        workspace_id: &str,
        message: &str,
        mode: &str,
        attachments: &[String],
    ) -> String {
        let message = message.trim();
        let Some(ws) = self.store.workspace(workspace_id).filter(|w| !w.archived) else {
            return format!("message_workspace: no open workspace {workspace_id}");
        };
        let imgs = crate::attachments::user_images_by_ids(
            &self.data_dir,
            APP_CHAT_ATTACHMENTS_ID,
            attachments,
        );
        if let Some(id) = attachments
            .iter()
            .find(|id| !imgs.iter().any(|i| i.id == sanitize_attachment_id(id)))
        {
            return format!("message_workspace: no attached image {id} in this chat");
        }
        let action = match parse_committed_prompt_line(message) {
            Some((slash, args)) => match self.lookup_prompt_action(&slash, false, None) {
                Some(p) if args.is_empty() || prompt_takes_args(Some(&p)) => Some((p, args)),
                Some(p) => {
                    return format!("message_workspace: /{} takes no arguments", p.slash);
                }
                // A bare unknown /word is a guessed action; `/skill text` and prose pass through.
                None if args.is_empty()
                    && wrap_activated_skills(message, &ws.worktree_path, None) == message =>
                {
                    return self.unknown_prompt_action(&slash);
                }
                None => None,
            },
            None => None,
        };
        if action.is_some() || !mode.is_empty() {
            return self
                .start_workspace_action_from_app(code, &ws, message, mode, action, &imgs)
                .await;
        }
        let display = format!("From Ask Recur: {message}");
        let prev = self.arm_app_report(workspace_id, code, APP_REPORT_ARMED);
        let reports = if prev.is_some() {
            " You get a turn here with its report when it finishes."
        } else {
            ""
        };
        match self
            .deliver_workspace_message(&ws, message, &imgs, APP_STEER_PREFIX, &display, true)
            .await
        {
            Delivered::Steered | Delivered::LoopSteered => {
                if prev.is_some() {
                    self.reopen_app_report(workspace_id);
                }
                format!(
                    "Steered the workspace's running agent; it continues with the message.{reports}"
                )
            }
            Delivered::Started => format!(
                "The workspace was idle, so this started a new Agent chat turn with the message.{reports}"
            ),
            Delivered::Busy => {
                if let Some(prev) = prev {
                    self.restore_app_report(workspace_id, prev);
                }
                format!(
                    "message_workspace: {workspace_id} is busy (starting, mid-phase, or waiting on a question); answer its question or try again later"
                )
            }
        }
    }

    fn unknown_prompt_action(&self, slash: &str) -> String {
        let disabled = self.settings().disabled_bundle_prompts;
        let list: Vec<String> = self
            .discover_loop_catalog()
            .map(|c| c.prompts)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !p.slash.is_empty() && !disabled.contains(&p.id))
            .map(|p| match p.mode.as_str() {
                "" => format!("/{} ({})", p.slash, p.name),
                m => format!("/{} ({}, {m})", p.slash, p.name),
            })
            .collect();
        format!(
            "message_workspace: no prompt action /{slash}. Available: {}",
            list.join(", ")
        )
    }

    /// A prompt action or a turn in `mode`, as the dock starts it: the action
    /// runs first, then its prompt goes to the nearest idle chat in its mode,
    /// else a new chat. Never steers, so the workspace must be settled.
    async fn start_workspace_action_from_app(
        &self,
        app_code: &str,
        ws: &Workspace,
        message: &str,
        mode: &str,
        action: Option<(PromptAction, String)>,
        imgs: &[UserImage],
    ) -> String {
        let mode = match &action {
            Some((p, _)) => {
                let own = if p.mode.is_empty() {
                    CHAT_MODE_AGENT
                } else {
                    p.mode.as_str()
                };
                if !mode.is_empty() && mode != own {
                    return format!(
                        "message_workspace: /{} runs in {own} mode; omit mode to run it",
                        p.slash
                    );
                }
                own
            }
            None if mode.is_empty() => CHAT_MODE_AGENT,
            None => mode,
        };
        if normalize_chat_mode(mode) != mode {
            return format!("message_workspace: unknown mode {mode}");
        }
        if ws.worktree_path.is_empty() || !self.child_settled_for_chat(&ws.id) {
            return format!(
                "message_workspace: {} is busy (starting, running, or waiting on a question); answer its question, wait for it to finish, or send a plain message to steer it",
                ws.id
            );
        }
        if ws.is_pr_chat_host() && (mode == CHAT_MODE_AGENT || mode == CHAT_MODE_LOOP) {
            return format!(
                "message_workspace: {} is a pull request chat; {mode} mode needs a workspace created from the pull request",
                ws.id
            );
        }
        let (text, display, fresh) = match &action {
            Some((p, args)) => {
                let opts = ExpandOpts {
                    worktree: ws.worktree_path.clone(),
                    workspace_id: ws.id.clone(),
                    ..ExpandOpts::default()
                };
                match self
                    .run_prompt_action(&CancellationToken::new(), p, &opts, args)
                    .await
                {
                    Ok(out) if out.prompt.trim().is_empty() => {
                        return format!(
                            "Ran {} with nothing to send to the agent. {}",
                            p.name, out.display
                        )
                        .trim_end()
                        .to_owned();
                    }
                    Ok(out) if out.display.trim().is_empty() => {
                        (out.prompt, p.name.clone(), p.fresh_session)
                    }
                    Ok(out) => (out.prompt, out.display, p.fresh_session),
                    Err(e) => return format!("message_workspace: {} couldn't run: {e}", p.name),
                }
            }
            None => (
                message.to_owned(),
                format!("From Ask Recur: {message}"),
                false,
            ),
        };
        let group = action.as_ref().map_or("", |(p, _)| p.tab_group.trim());
        let tabs = self.list_workspace_chats(&ws.id);
        let pick = pick_prompt_tab(&PromptTabQuery {
            tabs: &tabs,
            active_code: "",
            mode,
            group,
            is_busy: &|c| self.live_chat_turn(&ws.id, c).is_some(),
            tab_mode: &|t| normalize_chat_mode(&t.mode).to_owned(),
            started: Some(&|t| self.chat_has_user_message(&ws.id, &t.code)),
            drafted: None,
            conductor_locked: Some(&|c| self.chat_loop_started(&ws.id, c)),
        });
        let tab = match pick {
            PromptTabPick::Select(c) => c,
            PromptTabPick::Current | PromptTabPick::Create => {
                let c = self.create_workspace_chat(&ws.id).await.code;
                if c.is_empty() {
                    return format!("message_workspace: could not open a chat in {}", ws.id);
                }
                self.bus
                    .publish(EngineEvent::WorkspaceHoisted(WorkspaceHoisted {
                        chats_changed: true,
                        workspace_id: ws.id.clone(),
                        ..WorkspaceHoisted::default()
                    }));
                c
            }
        };
        if !group.is_empty() {
            self.remember_workspace_chat_prompt_group(&ws.id, &tab, group)
                .await;
        }
        if let Some((p, _)) = &action
            && mode == CHAT_MODE_LOOP
            && !p.loop_id.trim().is_empty()
        {
            let policy = self.action_policy(ws, &tab, p.loop_id.trim());
            self.remember_chat_loop_policy(&ws.id, &tab, p.loop_id.trim(), &policy)
                .await;
        }
        let prev = self.arm_app_report(&ws.id, app_code, APP_REPORT_ARMED);
        let reports = prev.is_some();
        let (model, flags, _) = self.workspace_chat_selection(&ws.id, &tab);
        let atts: Vec<ChatAttachment> = imgs
            .iter()
            .map(|i| ChatAttachment {
                id: i.id.clone(),
                name: i.name.clone(),
                mime: i.mime.clone(),
                data: i.data.clone(),
            })
            .collect();
        let (eng, id, c, md) = (self.arc(), ws.id.clone(), tab.clone(), mode.to_owned());
        tokio::spawn(async move {
            eng.send_workspace_turn(
                &id,
                &c,
                &text,
                &model,
                Some(&flags),
                &atts,
                &md,
                &display,
                fresh,
            )
            .await;
            // A workflow engage runs no chat turn, so nothing else re-arms the report.
            if md == CHAT_MODE_LOOP && eng.chat_loop_started(&id, &c) {
                eng.reopen_app_report(&id);
            }
            // Still armed means nothing went live: the human's next turn must not report.
            if let Some(prev) = prev
                && eng
                    .store
                    .workspace(&id)
                    .and_then(|w| w.fan_out)
                    .is_some_and(|f| f.outcome == APP_REPORT_ARMED)
            {
                eng.restore_app_report(&id, prev);
            }
        });
        let what = action
            .as_ref()
            .map_or_else(|| format!("{mode} turn"), |(p, _)| p.name.clone());
        let reports = if reports {
            " You get a turn here with its report when it finishes."
        } else {
            ""
        };
        format!("Started {what} in chat {tab} ({mode} mode).{reports}")
    }

    /// The Inbox's message to a workspace's agent (Fix checks): steers a live
    /// turn or workflow, else starts a turn. No Ask Recur report.
    pub async fn message_workspace_from_inbox(
        &self,
        workspace_id: &str,
        message: &str,
    ) -> Result<String, String> {
        let message = message.trim();
        let Some(ws) = self.store.workspace(workspace_id).filter(|w| !w.archived) else {
            return Err(format!("No open workspace {workspace_id}"));
        };
        match self
            .deliver_workspace_message(&ws, message, &[], "", message, true)
            .await
        {
            Delivered::Steered | Delivered::LoopSteered => Ok("Sent to the running agent".into()),
            Delivered::Started => Ok("Started a turn on the workspace".into()),
            Delivered::Busy => Err("The workspace is busy; try again shortly".into()),
        }
    }

    /// Steers the live Agent chat turn or running workflow, else (when
    /// `start_idle`) starts a new turn on the settled Agent chat. A steer
    /// cannot carry image blocks, so it names the images' files instead.
    async fn deliver_workspace_message(
        &self,
        ws: &Workspace,
        message: &str,
        imgs: &[UserImage],
        steer_prefix: &str,
        display: &str,
        start_idle: bool,
    ) -> Delivered {
        let mut noted = message.to_owned();
        if !imgs.is_empty() {
            noted.push_str("\n\nAttached images:");
            for i in imgs {
                noted.push_str(&format!("\n- {}", self.data_dir.join(&i.path).display()));
            }
        }
        let steer = format!("{steer_prefix}{noted}");
        let prefix = chat_turn_key(&ws.id, "");
        let mut code = PAIR_AGENT_CODE.to_owned();
        for (key, _) in self.live_chat_turns() {
            let Some(tab) = key.strip_prefix(&prefix) else {
                continue;
            };
            if !is_pair_chat_code(tab) {
                continue;
            }
            if tab == PAIR_AGENT_CODE {
                code = tab.to_owned();
                break;
            }
            if code == PAIR_AGENT_CODE {
                code = tab.to_owned();
            }
        }
        if self.try_inject_chat(&ws.id, &code, &steer, display).await {
            return Delivered::Steered;
        }
        if let Some(lp) = self.running_loop_by_id(&ws.id) {
            lp.queue_steer(&noted);
            return Delivered::LoopSteered;
        }
        if !start_idle || ws.worktree_path.is_empty() || !self.child_settled_for_chat(&ws.id) {
            return Delivered::Busy;
        }
        let (model, flags, mode) = self.workspace_chat_selection(&ws.id, &code);
        let (eng, id, m, d) = (
            self.arc(),
            ws.id.clone(),
            message.to_owned(),
            display.to_owned(),
        );
        let atts: Vec<ChatAttachment> = imgs
            .iter()
            .map(|i| ChatAttachment {
                id: i.id.clone(),
                name: i.name.clone(),
                mime: i.mime.clone(),
                data: i.data.clone(),
            })
            .collect();
        tokio::spawn(async move {
            eng.send_workspace_message(&id, &code, &m, &model, Some(&flags), &atts, &mode, &d)
                .await;
        });
        Delivered::Started
    }

    /// read_artifact with a workspace_id scoped to own children.
    pub fn read_child_artifact_from_chat(
        &self,
        parent_id: &str,
        child_id: &str,
        artifact_id: &str,
    ) -> crate::Result<String> {
        if self.chat_child(parent_id, child_id).is_none() {
            return Err(crate::EngineError(format!(
                "read_artifact: {child_id} is not a child of this workspace"
            )));
        }
        self.read_artifact(child_id, artifact_id)
    }

    /// The archive_child tool: closes a settled child without merging (its
    /// worktree and branch go).
    pub async fn archive_child_from_chat(&self, parent_id: &str, child_id: &str) -> String {
        let Some(child) = self.chat_child(parent_id, child_id).filter(|c| !c.archived) else {
            return format!("archive_child: {child_id} is not a live child of this workspace");
        };
        if !self.child_settled_for_chat(child_id) {
            return format!(
                "archive_child: {child_id} is still running; stop it or wait for it to settle"
            );
        }
        let mut dropped = 0;
        if let Some(parent) = self.store.workspace(parent_id)
            && !child.worktree_path.is_empty()
            && let Some(proj) = self.store.project(&parent.project_id)
        {
            dropped = tokio::time::timeout(
                Duration::from_secs(30),
                self.git_manager(&proj.repo_path)
                    .commits_ahead(&child.worktree_path, &parent.branch),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(0);
        }
        self.set_chat_child_outcome(parent_id, child_id, CHILD_OUTCOME_CLOSED, "");
        if let Some(u) = self.store.update_workspace(child_id, |w| {
            w.state = WorkspaceState::Stopped;
            w.status_label = status_label(&WorkspaceState::Stopped);
            w.phase = "closed by parent".into();
            w.group = Group::Ready;
            w.checkpoint = None;
        }) {
            self.publish_loop_updated(&u.id, u.state.clone(), &u.phase, u.iteration);
        }
        if let Err(e) = self.remove_workspace(child_id).await {
            return format!("archive_child: {e}");
        }
        if dropped > 0 {
            return format!(
                "Archived subagent {} ({:?}) without merging: its worktree and branch {} are deleted, discarding {dropped} unmerged commit(s).",
                child.id, child.goal, child.branch
            );
        }
        format!(
            "Archived subagent {} ({:?}): its worktree and branch {} are deleted; it had no unmerged commits.",
            child.id, child.goal, child.branch
        )
    }

    fn merge_child_lock(&self, parent_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.merge_child_locks
                .lock()
                .entry(parent_id.to_owned())
                .or_default(),
        )
    }

    /// The merge_child tool: merges the child's branch `--no-ff` into the
    /// parent worktree now and archives it. The parent is mid-turn, so it
    /// commits first and resolves conflicts itself.
    pub async fn merge_child_from_chat(&self, parent_id: &str, child_id: &str) -> String {
        let _change = match self.change(child_id) {
            Ok(c) => c,
            Err(e) => return format!("Refused: {e}"),
        };
        let not_live = || format!("merge_child: {child_id} is not a live child of this workspace");
        let running =
            || format!("merge_child: {child_id} is still running; try again when it settles");
        if self
            .chat_child(parent_id, child_id)
            .filter(|c| !c.archived)
            .is_none()
        {
            return not_live();
        }
        if !self.child_settled_for_chat(child_id) {
            return running();
        }
        let lock = self.merge_child_lock(parent_id);
        let _held = lock.lock().await;
        let Some(child) = self.chat_child(parent_id, child_id).filter(|c| !c.archived) else {
            return not_live();
        };
        if !self.child_settled_for_chat(child_id) {
            return running();
        }
        if child.worktree_path.is_empty() {
            return format!(
                "merge_child: {child_id} has no worktree (it never started); archive_child {child_id} instead"
            );
        }
        let Some(parent) = self.store.workspace(parent_id) else {
            return "merge_child: parent workspace not found".into();
        };
        let Some(proj) = self.store.project(&parent.project_id) else {
            return "merge_child: project not found".into();
        };
        let deadline = Instant::now() + Duration::from_secs(120);
        let timed_out = || "context deadline exceeded".to_owned();
        let git = self.git_manager(&proj.repo_path);
        let label = format!(
            "subagent {} ({:?}, branch {})",
            child.id, child.goal, child.branch
        );
        if until(deadline, git.merge_head(&parent.worktree_path))
            .await
            .unwrap_or(false)
        {
            return format!(
                "merge_child: a merge is in progress in this worktree. Resolve it and git commit (or git merge --abort), then call merge_child {} again.",
                child.id
            );
        }
        let dirty = until(deadline, recur_git::status_map(&parent.worktree_path))
            .await
            .flatten()
            .map_or(0, |m| m.len());
        if dirty > 0 {
            return format!(
                "merge_child: this worktree has {dirty} uncommitted change(s). Commit them first, then call merge_child {} again.",
                child.id
            );
        }
        let (name, email) = match until(deadline, recur_git::identity(&parent.worktree_path)).await
        {
            Some(Ok(id)) => id,
            Some(Err(e)) => return format!("merge_child: {e}"),
            None => return format!("merge_child: {}", timed_out()),
        };
        match until(
            deadline,
            git.commit(
                &child.worktree_path,
                "WIP: uncommitted child work",
                &name,
                &email,
            ),
        )
        .await
        {
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                return format!("merge_child: saving the child's uncommitted work failed: {e}");
            }
            None => {
                return format!(
                    "merge_child: saving the child's uncommitted work failed: {}",
                    timed_out()
                );
            }
        }
        let conflicts = match until(
            deadline,
            git.merge_into(
                &parent.worktree_path,
                &child.branch,
                &format!("Merge subagent: {}", truncate(&child.goal, 60)),
                &name,
                &email,
            ),
        )
        .await
        {
            Some(Ok(c)) => c,
            Some(Err(e)) => {
                return format!("merge_child: merging {label} failed: {e}. Its branch is kept.");
            }
            None => {
                return format!(
                    "merge_child: merging {label} failed: {}. Its branch is kept.",
                    timed_out()
                );
            }
        };
        if !conflicts.is_empty() {
            self.set_chat_child_outcome(
                parent_id,
                child_id,
                &format!("conflict: {}", conflicts.join(", ")),
                "",
            );
            return format!(
                "Merged {label} with conflicts in: {}. Resolve the markers, stage the files, run `git commit --no-edit`, then call merge_child {} again to archive it.",
                conflicts.join(", "),
                child.id
            );
        }
        self.set_chat_child_outcome(parent_id, child_id, CHILD_OUTCOME_MERGED, "");
        self.finish_child(&child.id).await;
        format!("Merged {label} into this worktree and archived it.")
    }
}

fn turn_key(t: &Arc<ChatTurn>) -> usize {
    Arc::as_ptr(t) as usize
}
