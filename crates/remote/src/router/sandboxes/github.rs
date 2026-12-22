//! What a sandbox's workspace would fetch from its remote is fetched by the place that has the
//! project and carried in (`docs/places.md`, Sandboxes, "Pull requests").

use super::*;
use crate::router::Named;
use recur_domain::{UpdateWorkspaceResult, WorkspaceLandState, WorkspaceState};
use recur_engine::workspace::create::normalize_pr_branch;

impl Router {
    /// The key of the sandbox a workspace is in.
    fn box_holding(&self, id: &str) -> Option<String> {
        self.place_of(id).filter(|key| self.is_box(key))
    }

    /// Landing on a base with no remote would land only in the box, which nothing carries back.
    pub(in crate::router) async fn workspaces_merge_workspace(
        &self,
        id: &str,
        method: &str,
    ) -> Result<Workspace> {
        let Some(key) = self.box_holding(id) else {
            return match self.route(&[Named::Id(id)])? {
                Some(m) => m.workspaces.merge_workspace(id, method).await,
                None => self.local.workspaces.merge_workspace(id, method).await,
            };
        };
        self.awake_box(&key).await?;
        let there = self.on_machine(&key)?;
        let land = there.workspaces.workspace_land_state(id).await?;
        if land.remote.is_empty() {
            return Err(Error::new(
                "This project has no remote, so a merge in its sandbox would stay there. Move the workspace out to merge it.",
            ));
        }
        there.workspaces.merge_workspace(id, method).await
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
