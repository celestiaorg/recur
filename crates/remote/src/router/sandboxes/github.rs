//! A sandbox holds no forge credentials: its workspace's pull request is pushed and opened here,
//! from the code of the place that has the project, and what it would fetch is fetched there and
//! carried in (`docs/places.md`, Sandboxes, "Pull requests").

use super::*;
use crate::router::Named;
use recur_domain::{UpdateWorkspaceResult, WorkspaceLandState, WorkspaceState, run_active};
use recur_engine::workspace::create::normalize_pr_branch;

impl Router {
    /// The key of the sandbox a workspace is in.
    fn box_holding(&self, id: &str) -> Option<String> {
        self.place_of(id).filter(|key| self.is_box(key))
    }

    pub(in crate::router) async fn workspaces_open_workspace_pr(
        &self,
        id: &str,
        force: bool,
    ) -> Result<String> {
        let Some(key) = self.box_holding(id) else {
            return match self.route(&[Named::Id(id)])? {
                Some(m) => m.workspaces.open_workspace_pr(id, force).await,
                None => self.local.workspaces.open_workspace_pr(id, force).await,
            };
        };
        self.awake_box(&key).await?;
        let rec = self.boxes.of_machine(&key);
        let rec = rec.ok_or_else(|| Error::new("sandbox not found"))?;
        let (home, there) = (self.services_for(&rec.project)?, self.on_machine(&key)?);
        if !home.projects.get_project(&rec.project).await?.pr_on_github {
            return there.workspaces.open_workspace_pr(id, force).await;
        }
        let w = there.workspaces.get_workspace(id).await?;
        if w.has_run() && run_active(&w.state) {
            return Err(Error::new(
                "a workflow is running: wait until it pauses, then open a PR",
            ));
        }
        let land = there.workspaces.workspace_land_state(id).await?;
        if land.dirty || land.unmerged {
            return Err(Error::new(
                "commit or discard uncommitted changes first: they would not be included in the PR",
            ));
        }
        let tip = there.projects.branch_tip(&w.project_id, &w.branch).await?;
        self.take_branch(&there, &w, &home, &rec.project, &tip)
            .await?;
        home.prs.open_branch_pr(&rec.project, &w, &tip, force).await
    }

    /// Landing pushes its base, which a sandbox cannot.
    pub(in crate::router) async fn workspaces_merge_workspace(
        &self,
        id: &str,
        method: &str,
    ) -> Result<Workspace> {
        if self.box_holding(id).is_some() {
            return Err(Error::new(
                "Sandboxes can't push. Open a pull request and merge it instead.",
            ));
        }
        match self.route(&[Named::Id(id)])? {
            Some(m) => m.workspaces.merge_workspace(id, method).await,
            None => self.local.workspaces.merge_workspace(id, method).await,
        }
    }

    /// Has the commit of a workspace's branch, from the machine it is on, in `to`'s copy of
    /// the project, on no branch.
    async fn take_branch(
        &self,
        from: &Services,
        w: &Workspace,
        to: &Services,
        project: &str,
        tip: &str,
    ) -> Result<()> {
        let have = to.projects.put_branch(project, "", tip, &None).await?;
        if have.is_empty() {
            return Ok(());
        }
        let bundle = from.projects.bundle_branch(&w.project_id, &w.branch, &have);
        let part = bundle.await?;
        self.carry_part(from, to, &part, &|_| {}).await?;
        let part = Some(part);
        let put = to.projects.put_branch(project, "", tip, &part);
        match put.await?.is_empty() {
            true => Ok(()),
            false => Err(Error::new(format!("couldn't transfer branch {}", w.branch))),
        }
    }

    pub(in crate::router) async fn workspaces_update_workspace_with_base(
        &self,
        workspace_id: &str,
        method: &str,
    ) -> Result<UpdateWorkspaceResult> {
        let Some(key) = self.box_holding(workspace_id) else {
            return match self.route(&[Named::Id(workspace_id)])? {
                Some(m) => {
                    m.workspaces
                        .update_workspace_with_base(workspace_id, method)
                        .await
                }
                None => {
                    let local = &self.local.workspaces;
                    local.update_workspace_with_base(workspace_id, method).await
                }
            };
        };
        self.awake_box(&key).await?;
        self.carry_base(&key, workspace_id).await?;
        let there = self.on_machine(&key)?;
        there
            .workspaces
            .update_workspace_with_base(workspace_id, method)
            .await
    }

    pub(in crate::router) async fn workspaces_pull_workspace_pr(
        &self,
        workspace_id: &str,
    ) -> Result<UpdateWorkspaceResult> {
        let Some(key) = self.box_holding(workspace_id) else {
            return match self.route(&[Named::Id(workspace_id)])? {
                Some(m) => m.workspaces.pull_workspace_pr(workspace_id).await,
                None => self.local.workspaces.pull_workspace_pr(workspace_id).await,
            };
        };
        self.awake_box(&key).await?;
        let rec = self.boxes.of_machine(&key);
        let rec = rec.ok_or_else(|| Error::new("sandbox not found"))?;
        let home = self.services_for(&rec.project)?;
        let there = self.on_machine(&key)?;
        if home.projects.get_project(&rec.project).await?.pr_on_github {
            let w = there.workspaces.get_workspace(workspace_id).await?;
            let head = format!("origin/{}", normalize_pr_branch(&w.branch));
            self.fetched_into_box(&rec.project, &key, &w, &head).await?;
        }
        there.workspaces.pull_workspace_pr(workspace_id).await
    }

    /// Refreshes what the titlebar compares against. A box's base is carried in only while it
    /// is up: a view's refresh wakes nothing.
    pub(in crate::router) async fn workspaces_fetch_working_copy_upstream(
        &self,
        id: &str,
    ) -> Result<WorkspaceLandState> {
        let Some(key) = self.box_holding(id) else {
            return match self.route(&[Named::Id(id)])? {
                Some(m) => m.workspaces.fetch_working_copy_upstream(id).await,
                None => self.local.workspaces.fetch_working_copy_upstream(id).await,
            };
        };
        if self.remote(&key).is_some_and(|r| r.connected())
            && let Err(e) = self.carry_base(&key, id).await
        {
            tracing::info!("the base of {id} in its sandbox: {e}");
        }
        self.on_machine(&key)?
            .workspaces
            .fetch_working_copy_upstream(id)
            .await
    }

    /// A pull request of a sandbox's workspace merged where its row is: the workspace in the box
    /// is merged too. Only the Manager, which has the box, tells it.
    pub(in crate::router) fn merged_in_box(&self, ev: &AppEvent) {
        let AppEvent::PrUpdated(e) = ev else {
            return;
        };
        let (Some("Merged"), Some(id)) = (e.state.as_deref(), &e.workspace_id) else {
            return;
        };
        let Some(key) = self.box_holding(id) else {
            return;
        };
        let Some(r) = self
            .remote(&key)
            .filter(|_| self.boxes.of_machine(&key).is_some())
        else {
            return;
        };
        let listed = r
            .rows
            .lock()
            .workspaces
            .iter()
            .find(|w| w.id == *id)
            .cloned();
        if listed.is_some_and(|w| w.state == WorkspaceState::Merged) {
            return;
        }
        let (Ok(there), id) = (r.services(), id.clone()) else {
            return;
        };
        self.handle.spawn(async move {
            if let Err(e) = there.workspaces.mark_workspace_merged(&id).await {
                tracing::warn!("{id} merged, and its sandbox did not hear it: {e}");
            }
        });
    }

    async fn awake_box(&self, key: &str) -> Result<()> {
        let me = self.me.upgrade();
        me.ok_or_else(|| Error::new("Recur is closing."))?
            .awake(key)
            .await
    }

    /// Has the base of a box's workspace there be where it is in the place that has the project,
    /// fetched there: a box cannot fetch. Under the name the box compares against.
    async fn carry_base(&self, key: &str, id: &str) -> Result<()> {
        let rec = self.boxes.of_machine(key);
        let rec = rec.ok_or_else(|| Error::new("sandbox not found"))?;
        let there = self.on_machine(key)?;
        let land = there.workspaces.workspace_land_state(id).await?;
        let base = land.base.strip_prefix("origin/").unwrap_or(&land.base);
        if base.is_empty() {
            return Ok(());
        }
        let name = match land.remote.is_empty() {
            true => base.to_owned(),
            false => format!("origin/{base}"),
        };
        let w = there.workspaces.get_workspace(id).await?;
        self.fetched_into_box(&rec.project, key, &w, &name).await
    }

    /// `name` in the box of `w` as the place that has the project has it after fetching it.
    async fn fetched_into_box(
        &self,
        project: &str,
        key: &str,
        w: &Workspace,
        name: &str,
    ) -> Result<()> {
        let home = self.services_for(project)?;
        let tip = home.projects.fetch_branch_tip(project, name).await?;
        self.send_base(project, key, &w.project_id, name, &tip)
            .await
    }
}
