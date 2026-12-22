//! The calls that are more than one machine's: merged lists and totals, reordering, and what
//! this window looks at. `methods.txt` marks them `custom`; a missing one fails the build.

use std::collections::BTreeMap;
use std::time::Duration;

use recur_domain::insights::InsightsReport;
use recur_domain::{
    AttentionCounts, BriefingSnapshot, ChatAttachment, Commit, FileDiff, InboxItem,
    PermissionRequest, Pr, Project, ProjectGroup, Resource, ScheduledPrompt, UserQuestion,
    Workspace, WorkspaceChatTab, machine_of,
};
use recur_services::api::{Asset, AssetError, TerminalDockChrome};
use recur_services::{Error, Result, Services};

use super::joins::held_by;
use super::rows::{Lists, Rows};
use super::{Named, Router, WINDOW, bare};
use crate::ids::url_machine;
use crate::place::Seat;

/// How long drafts of a pull request are waited for.
const HELD: Duration = Duration::from_secs(3);

/// Of a total that a machine says: none outweighs the others', or takes from them.
fn count(n: i64) -> i64 {
    n.clamp(0, 10_000)
}

type Flags = BTreeMap<String, String>;

impl Router {
    /// `local`, then each machine's last rows, without those about a workspace (`of`) that
    /// another machine has.
    fn merged<T>(
        &self,
        mut local: Vec<T>,
        list: Lists,
        rows: impl Fn(&Rows) -> Vec<T>,
        of: impl Fn(&T) -> &str,
    ) -> Vec<T> {
        for r in self.remotes() {
            let theirs = r.read(list, &rows).into_iter();
            local.extend(theirs.filter(|t| !self.seats.elsewhere(Some(&r.key), of(t))));
        }
        local
    }

    fn revalidate(&self, list: Lists) {
        self.remotes().iter().for_each(|r| r.revalidate(list));
    }

    // ---- lists ----

    pub(super) async fn projects_list_projects(&self) -> Result<Vec<Project>> {
        let local = self.local.projects.list_projects().await?;
        self.know_projects(&local).await;
        self.revalidate(Lists::PROJECTS);
        Ok(self.merge_projects(local))
    }

    pub(super) async fn projects_list_project_groups(&self) -> Result<Vec<ProjectGroup>> {
        let local = self.local.projects.list_project_groups().await?;
        self.revalidate(Lists::GROUPS);
        Ok(self.merge_groups(local))
    }

    pub(super) async fn projects_list_scheduled_prompts(
        &self,
        project_id: &str,
    ) -> Result<Vec<ScheduledPrompt>> {
        let local = match machine_of(project_id) {
            Some(_) => Vec::new(),
            None => {
                let here = &self.local.projects;
                here.list_scheduled_prompts(project_id).await?
            }
        };
        self.revalidate(Lists::SCHEDULES);
        let of = |p: &&ScheduledPrompt| project_id.is_empty() || p.project_id == project_id;
        let theirs = |r: &Rows| r.schedules.iter().filter(of).cloned().collect();
        Ok(self.merged(local, Lists::SCHEDULES, theirs, |_| ""))
    }

    pub(super) async fn local_workspaces(&self) -> Result<Vec<Workspace>> {
        let asked = self.seats.now();
        let all = self.local.workspaces.list_workspaces().await?;
        self.seats.listed(None, asked, all.iter().map(Seat::from));
        Ok(all)
    }

    pub(super) async fn workspaces_list_workspaces(&self) -> Result<Vec<Workspace>> {
        let mut out = self.local_workspaces().await?;
        let owned = |at: Option<&str>, w: &Workspace| {
            !recur_domain::is_permanent(&w.id) || self.seats.owns(at, &w.id)
        };
        // A row whose workspace just went to a place that has not listed it yet stands in for it.
        let mut left: Vec<Workspace> = out.extract_if(.., |w| !owned(None, w)).collect();
        let here = out.len();
        for r in self.remotes() {
            let rows = r.read(Lists::WORKSPACES, |rows| rows.workspaces.clone());
            for w in rows {
                match owned(Some(&r.key), &w) {
                    true => out.push(w),
                    false => left.push(w),
                }
            }
        }
        for mut w in left {
            let there = self.seats.owner(&w.id);
            if !self.seats.lists(there.as_deref(), &w.id) && out.iter().all(|o| o.id != w.id) {
                w.released = None;
                out.push(w);
            }
        }
        // Those of sandboxes that have not listed them, or do not exist any more.
        for w in self.sandbox_rows() {
            if out.iter().all(|o| o.id != w.id) {
                out.push(w);
            }
        }
        // Each machine's are newest first.
        if out.len() > here {
            out.sort_by_key(|w| std::cmp::Reverse(w.created_at));
        }
        Ok(out)
    }

    pub(super) async fn prs_list_prs(&self) -> Result<Vec<Pr>> {
        let local = self.local.prs.list_prs().await?;
        self.know_prs(&local).await;
        Ok(self.merge_prs(local))
    }

    /// The services of the machine whose row a pull request is while it can be asked what the
    /// request is; else of the one that has its workspace.
    fn pr_home(&self, id: &str) -> Result<Services> {
        let key = match self.pr_answers(id) {
            true => machine_of(id).map(str::to_owned),
            false => self.pr_place(id),
        };
        key.map_or_else(|| Ok(self.local.clone()), |key| self.on_machine(&key))
    }

    pub(super) async fn prs_get_pr(&self, id: &str) -> Result<Pr> {
        let home = self.pr_home(id)?;
        let Some(there) = self.pr_holder(id).filter(|_| self.pr_answers(id)) else {
            return home.prs.get_pr(id).await;
        };
        let theirs = self.on_machine(&there).map(|s| {
            let id = id.to_owned();
            // Views poll this off the runtime.
            self.handle
                .spawn(async move { tokio::time::timeout(HELD, s.prs.get_pr(&id)).await })
        });
        let mut pr = home.prs.get_pr(id).await?;
        let theirs = match theirs {
            Ok(asked) => asked.await.ok().and_then(|t| t.ok()?.ok()),
            Err(_) => None,
        };
        if let Some(theirs) = theirs.or_else(|| self.held_row(id)) {
            held_by(&mut pr, theirs);
        }
        Ok(pr)
    }

    pub(super) async fn prs_get_pr_files(&self, id: &str) -> Result<Vec<FileDiff>> {
        self.pr_home(id)?.prs.get_pr_files(id).await
    }

    pub(super) async fn prs_get_pr_commits(&self, id: &str) -> Result<Vec<Commit>> {
        self.pr_home(id)?.prs.get_pr_commits(id).await
    }

    pub(super) async fn prs_get_commit_diff(&self, id: &str, hash: &str) -> Result<Commit> {
        self.pr_home(id)?.prs.get_commit_diff(id, hash).await
    }

    /// Local rows at once; a machine's sweep arrives as its `prs.synced` events.
    pub(super) async fn prs_sync_github_prs(&self) -> Result<Vec<Pr>> {
        for r in self.remotes().into_iter().filter(|r| r.connected()) {
            let Ok(s) = r.services() else { continue };
            self.handle.spawn(async move {
                if s.prs.sync_github_prs().await.is_ok() {
                    r.reload(Lists::PRS, None);
                }
            });
        }
        let local = self.local.prs.sync_github_prs().await?;
        self.know_prs(&local).await;
        Ok(self.merge_prs(local))
    }

    pub(super) async fn inbox_get_inbox(&self) -> Result<Vec<InboxItem>> {
        let local = self.local.inbox.get_inbox().await?;
        let rows = |r: &Rows| r.inbox.clone();
        Ok(self.merged(local, Lists::INBOX, rows, |i| &i.workspace_id))
    }

    pub(super) async fn permissions_list_pending_permissions(
        &self,
    ) -> Result<Vec<PermissionRequest>> {
        let local = self.local.permissions.list_pending_permissions().await?;
        let rows = |r: &Rows| r.permissions.clone();
        Ok(self.merged(local, Lists::PERMISSIONS, rows, |p| &p.workspace_id))
    }

    pub(super) async fn questions_list_pending_questions(&self) -> Result<Vec<UserQuestion>> {
        let local = self.local.questions.list_pending_questions().await?;
        let rows = |r: &Rows| r.questions.clone();
        let mut all = self.merged(local, Lists::QUESTIONS, rows, |q| &q.workspace_id);
        for q in self.sandbox_questions() {
            if all.iter().all(|a| a.id != q.id) {
                all.push(q);
            }
        }
        Ok(all)
    }

    pub(super) async fn terminal_list_terminal_dock_chrome(
        &self,
    ) -> Result<Vec<TerminalDockChrome>> {
        let local = self.local.terminal.list_terminal_dock_chrome().await?;
        let rows = |r: &Rows| r.dock.clone();
        Ok(self.merged(local, Lists::DOCK, rows, |d| &d.workspace_id))
    }

    pub(super) async fn briefing_list_app_chats(&self) -> Result<Vec<WorkspaceChatTab>> {
        let local = self.local.briefing.list_app_chats().await?;
        Ok(self.with_app_chats(local))
    }

    pub(super) async fn briefing_close_app_chat(
        &self,
        code: &str,
    ) -> Result<Vec<WorkspaceChatTab>> {
        match self.route(&[Named::Id(code)])? {
            None => {
                let local = self.local.briefing.close_app_chat(code).await?;
                Ok(self.with_app_chats(local))
            }
            Some(m) => {
                let left = m.briefing.close_app_chat(code).await?;
                if let Some(r) = machine_of(code).and_then(|key| self.remote(key)) {
                    r.rows.lock().app_chats = left;
                }
                self.briefing_list_app_chats().await
            }
        }
    }

    /// Every host has an unused tab ready; only this machine's is shown.
    fn with_app_chats(&self, mut tabs: Vec<WorkspaceChatTab>) -> Vec<WorkspaceChatTab> {
        self.revalidate(Lists::APP_CHATS);
        for r in self.remotes() {
            let name = r.saved.lock().name.clone();
            let rows = r.read(Lists::APP_CHATS, |r| r.app_chats.clone());
            tabs.extend(rows.into_iter().filter(|t| t.updated_at > 0).map(|mut t| {
                t.title = format!("{} ({name})", t.title);
                t
            }));
        }
        tabs
    }

    // ---- totals ----

    pub(super) async fn workspaces_attention_counts(&self) -> Result<AttentionCounts> {
        let local = self.local.workspaces.attention_counts().await?;
        self.totals.lock().0 = local;
        Ok(self.merge_attention())
    }

    /// An unreachable machine's rows keep their badges, but not the dock's: nothing here can
    /// clear it.
    pub(super) fn merge_attention(&self) -> AttentionCounts {
        let mut sum = self.totals.lock().0.clone();
        for r in self.remotes() {
            let dock = r.connected() || self.sleeps(&r.key);
            r.read(Lists::ATTENTION, |rows| {
                let a = &rows.attention;
                sum.unseen += count(a.unseen);
                sum.inbox_unread += count(a.inbox_unread);
                sum.app_unseen += count(a.app_unseen);
                sum.dock += if dock { count(a.dock) } else { 0 };
                for (into, from) in [
                    (&mut sum.by_workspace, &a.by_workspace),
                    (&mut sum.by_project, &a.by_project),
                ] {
                    let mine = |id: &&String| !self.seats.elsewhere(Some(&r.key), id);
                    for (id, of) in from.iter().flatten().filter(|(id, _)| mine(id)) {
                        let into = into.get_or_insert_default();
                        *into.entry(id.clone()).or_default() += count(*of);
                    }
                }
            });
        }
        sum
    }

    pub(super) async fn settings_get_resource(&self) -> Result<Resource> {
        let local = self.local.settings.get_resource().await?;
        self.totals.lock().1 = local;
        Ok(self.merge_resource())
    }

    pub(super) fn merge_resource(&self) -> Resource {
        let mut sum = self.totals.lock().1.clone();
        for r in self.remotes().into_iter().filter(|r| r.connected()) {
            r.read(Lists::RESOURCE, |rows| {
                sum.loops_running += count(rows.resource.loops_running);
                sum.needs_you += count(rows.resource.needs_you);
                sum.iters_today += count(rows.resource.iters_today);
            });
        }
        sum
    }

    pub(super) async fn briefing_get_briefing(&self) -> Result<BriefingSnapshot> {
        let mut sum = self.local.briefing.get_briefing().await?;
        self.revalidate(Lists::BRIEFING);
        for r in self.remotes() {
            let b = r.read(Lists::BRIEFING, |r| r.briefing.clone());
            // What waits there now is not known while it is out of reach.
            if r.connected() {
                sum.counts.needs += count(b.counts.needs);
                sum.counts.working += count(b.counts.working);
                sum.counts.pickup += count(b.counts.pickup);
            }
            let theirs = b.workspaces.unwrap_or_default().into_iter();
            let mine = theirs.filter(|w| !self.seats.elsewhere(Some(&r.key), &w.workspace_id));
            sum.workspaces.get_or_insert_default().extend(mine);
        }
        Ok(sum)
    }

    /// The local report at once. The machines' reports for the range arrive in the background,
    /// and `machines.changed` says to ask again.
    pub(super) async fn insights_insights(
        &self,
        prev_start_ms: i64,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<InsightsReport> {
        let mut sum = self
            .local
            .insights
            .insights(prev_start_ms, start_ms, end_ms)
            .await?;
        let range = (prev_start_ms, start_ms, end_ms);
        for r in self.remotes() {
            if let Some(theirs) = r.insights(range) {
                merge_insights(&mut sum, &theirs);
            }
        }
        Ok(sum)
    }

    pub(super) async fn inbox_mark_all_inbox_read(&self) -> Result<i64> {
        for r in self.remotes().into_iter().filter(|r| r.connected()) {
            let Ok(s) = r.services() else { continue };
            self.handle.spawn(async move {
                let _ = s.inbox.mark_all_inbox_read().await;
                r.reload(Lists::INBOX.and(Lists::ATTENTION), None);
            });
        }
        self.local.inbox.mark_all_inbox_read().await
    }

    // ---- order ----

    pub(super) async fn projects_reorder_projects(&self, ids: &[String]) -> Result<()> {
        let here = local_ids(ids);
        self.local.projects.reorder_projects(&here).await?;
        self.keep_order(ids)
    }

    pub(super) async fn projects_reorder_project_groups(&self, ids: &[String]) -> Result<()> {
        let here = local_ids(ids);
        self.local.projects.reorder_project_groups(&here).await?;
        self.keep_order(ids)
    }

    /// Where other machines' rows are among the groups is this client's.
    pub(super) async fn projects_set_project_group(
        &self,
        project_id: &str,
        group_id: &str,
    ) -> Result<Project> {
        let here = machine_of(project_id).is_none();
        if here && machine_of(group_id).is_none() {
            let set = &self.local.projects;
            let p = set.set_project_group(project_id, group_id).await?;
            self.keep_group(project_id, None)?;
            return Ok(p);
        }
        self.keep_group(project_id, Some(group_id))?;
        let all = self.projects_list_projects().await?;
        let found = all.into_iter().find(|p| p.id == project_id);
        found.ok_or_else(|| Error::new("no such project"))
    }

    pub(super) async fn projects_update_project_run_config(&self, p: &Project) -> Result<Project> {
        let arranged = self.arranged_group(&p.id);
        let mut to = p.clone();
        let ids = [Named::Project(&p.id)];
        let Some(m) = self.route(&ids)? else {
            if arranged.is_some() {
                to.group_id = self.local.projects.get_project(&p.id).await?.group_id;
            }
            return self.local.projects.update_project_run_config(&to).await;
        };
        if arranged.is_some() {
            to.group_id = m.projects.get_project(&p.id).await?.group_id;
        }
        let out = m.projects.update_project_run_config(&to).await;
        self.wrote(&ids, Lists::PROJECTS).await;
        Ok(Project {
            group_id: p.group_id.clone(),
            ..out?
        })
    }

    // ---- what this window looks at ----

    pub(super) async fn workspaces_set_workspace_chat_focus(
        &self,
        workspace_id: &str,
        code: &str,
    ) -> Result<()> {
        self.look_at(WINDOW, workspace_id, code);
        let local = self.place_of(workspace_id).is_none();
        let (id, code) = if local {
            (workspace_id, code)
        } else {
            ("", "")
        };
        let here = &self.local.workspaces;
        here.set_workspace_chat_focus(id, code).await
    }

    pub(super) async fn briefing_set_app_chat_focus(
        &self,
        visible: bool,
        code: &str,
    ) -> Result<()> {
        self.look(WINDOW, |f| f.app_chat = visible.then(|| code.to_owned()));
        match machine_of(code) {
            None => self.local.briefing.set_app_chat_focus(visible, code).await,
            Some(_) => self.local.briefing.set_app_chat_focus(false, "").await,
        }
    }

    pub(super) async fn workspaces_set_chat_ui_occluded(&self, occluded: bool) -> Result<()> {
        self.look(WINDOW, |f| f.occluded = occluded);
        self.local.workspaces.set_chat_ui_occluded(occluded).await
    }

    pub(super) async fn workspaces_watch_workspace(&self, workspace_id: &str) -> Result<()> {
        self.look(WINDOW, |f| f.watched = workspace_id.to_owned());
        let local = self.place_of(workspace_id).is_none();
        let id = if local { workspace_id } else { "" };
        self.local.workspaces.watch_workspace(id).await
    }

    pub(super) async fn workspaces_unwatch_workspace(&self, workspace_id: &str) -> Result<()> {
        self.unwatch(WINDOW, workspace_id);
        match self.place_of(workspace_id) {
            None => self.local.workspaces.unwatch_workspace(workspace_id).await,
            Some(_) => Ok(()),
        }
    }

    /// `viewing` is context for the agent: one on another machine means nothing to it.
    pub(super) async fn briefing_send_app_message(
        &self,
        code: &str,
        text: &str,
        model: &str,
        flags: &Flags,
        viewing: &str,
        attachments: &[ChatAttachment],
    ) -> Result<String> {
        let viewing = if self.place_of(viewing).as_deref() == machine_of(code) {
            viewing
        } else {
            ""
        };
        match self.route(&[Named::Id(code)])? {
            Some(m) => {
                m.briefing
                    .send_app_message(code, text, model, flags, viewing, attachments)
                    .await
            }
            None => {
                self.local
                    .briefing
                    .send_app_message(code, &bare(text), model, flags, viewing, attachments)
                    .await
            }
        }
    }

    // ---- terminals and assets ----

    pub(super) async fn terminal_attach_terminal(&self, id: &str) -> Result<String> {
        match self.attach(WINDOW, id).await {
            Some(replay) => replay,
            None => self.local.terminal.attach_terminal(id).await,
        }
    }

    pub(super) async fn terminal_detach_terminal(&self, id: &str) -> Result<()> {
        match self.detach(WINDOW, id).await {
            Some(done) => done,
            None => self.local.terminal.detach_terminal(id).await,
        }
    }

    pub(super) async fn assets_fetch_asset(
        &self,
        url: &str,
    ) -> std::result::Result<Asset, AssetError> {
        match url_machine(&self.seats, url) {
            None => self.local.assets.fetch_asset(url).await,
            Some(key) => {
                let s = self
                    .on_machine(&key)
                    .map_err(|e| AssetError::new(503, e.message))?;
                s.assets.fetch_asset(url).await
            }
        }
    }
}

fn local_ids(ids: &[String]) -> Vec<String> {
    let here = ids.iter().filter(|id| machine_of(id).is_none());
    here.cloned().collect()
}

/// Sums what adds up. Typical waits and percentiles cannot be merged: the busier machine's stay.
fn merge_insights(into: &mut InsightsReport, from: &InsightsReport) {
    if from.preparing.is_some() || into.preparing.is_some() {
        return;
    }
    let busier = from.agent_ms > into.agent_ms;
    macro_rules! add {
        ($($($f:ident).+),* $(,)?) => {$( into.$($f).+ += from.$($f).+; )*};
    }
    add!(
        agent_ms,
        prev_agent_ms,
        tasks.total,
        tasks.finished,
        tasks.failed,
        tasks.stopped,
        tasks.running,
        tasks.from_you,
        tasks.from_agent,
        tasks.from_schedule,
        tasks.projects,
        asks.count,
        merged.total,
        merged.by_pr,
        merged.direct,
        merged.open_prs,
        split.commands_ms,
        split.model_ms,
        split.waiting_ms,
        handoffs.to_reviewer,
        handoffs.to_child,
        handoffs.review_loops,
        handoffs.review_settled,
        handoffs.unfinished,
        context.compactions,
        context.turns_over_90,
        tokens.input,
        tokens.cached,
        tokens.output,
        changes.added,
        changes.removed,
        changes.files,
    );
    if from.peak_agents > into.peak_agents {
        into.peak_agents = from.peak_agents;
        into.peak_at_ms = from.peak_at_ms;
    }
    if busier {
        into.asks.typical_wait_ms = from.asks.typical_wait_ms.or(into.asks.typical_wait_ms);
    }
    into.asks.longest_wait_ms = into.asks.longest_wait_ms.max(from.asks.longest_wait_ms);
    into.context.largest = into.context.largest.max(from.context.largest);
    for (a, b) in into.by_hour.iter_mut().zip(from.by_hour) {
        *a += b;
    }
    for (a, b) in into.by_weekday.iter_mut().zip(from.by_weekday) {
        *a += b;
    }
    for (why, n) in &from.tasks.failed_by {
        match into.tasks.failed_by.iter_mut().find(|(w, _)| w == why) {
            Some((_, m)) => *m += n,
            None => into.tasks.failed_by.push((why.clone(), *n)),
        }
    }
    into.tasks.failed_by.sort_by_key(|(_, n)| -n);
    for d in &from.days {
        match into.days.iter_mut().find(|x| x.date == d.date) {
            Some(x) => x.agent_ms += d.agent_ms,
            None => into.days.push(d.clone()),
        }
    }
    into.days.sort_by(|a, b| a.date.cmp(&b.date));
    for l in &from.lost {
        match into.lost.iter_mut().find(|x| x.kind == l.kind) {
            Some(x) => {
                x.ms += l.ms;
                x.count += l.count;
            }
            None => into.lost.push(l.clone()),
        }
    }
    into.lost.sort_by_key(|l| -l.ms);
    for m in &from.models {
        let same = |x: &&mut recur_domain::insights::ModelStats| {
            x.model == m.model && x.provider == m.provider
        };
        match into.models.iter_mut().find(same) {
            Some(x) => {
                x.agent_ms += m.agent_ms;
                x.runs += m.runs;
                x.commands += m.commands;
                x.failed_commands += m.failed_commands;
                x.tokens_in = match (x.tokens_in, m.tokens_in) {
                    (Some(a), Some(b)) => Some(a + b),
                    (a, b) => a.or(b),
                };
            }
            None => into.models.push(m.clone()),
        }
    }
    into.models.sort_by_key(|m| -m.agent_ms);
    for c in &from.commands {
        match into.commands.iter_mut().find(|x| x.name == c.name) {
            Some(x) => {
                x.total_ms += c.total_ms;
                x.calls += c.calls;
                x.max_ms = x.max_ms.max(c.max_ms);
                x.failed += c.failed;
                x.no_match += c.no_match;
            }
            None => into.commands.push(c.clone()),
        }
    }
    into.commands.sort_by_key(|c| -c.total_ms);
}
