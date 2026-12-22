use async_trait::async_trait;
use recur_domain::{
    BranchChoice, CopyFilesPreview, Project, ProjectGroup, SavePart, ScheduledPrompt,
};
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::api::DirListing;

/// How a project is set up on another machine. Nothing in it runs there: what its commands are is
/// for its code's `.recur/project.toml` and the person at that machine to say.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectInstall {
    /// Names this install, to cancel it.
    pub token: String,
    pub name: String,
    pub pic: String,
    pub color: String,
    pub base_branch: String,
    /// Joins it to the machines that have it, when no remote does.
    pub link: String,
    /// Where `origin` is; empty without a remote.
    pub remote: String,
    /// The code, put here by `put_project_bundle`, when the remote cannot be read from here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle: Option<SavePart>,
}

#[async_trait]
pub trait ProjectsService: Send + Sync {
    /// What another machine needs to have this project too.
    async fn export_project(&self, project_id: &str) -> Result<ProjectInstall>;

    /// Writes a project's branches into a file to be read in pieces; kept for an hour.
    async fn bundle_project(&self, project_id: &str) -> Result<SavePart>;

    /// A piece of a bundle, in base64. Empty past its end.
    async fn read_project_bundle(&self, sha256: &str, offset: i64) -> Result<String>;

    /// Adds a piece of a bundle, in base64, and answers how much of it is here.
    async fn put_project_bundle(&self, part: &SavePart, offset: i64, data: &str) -> Result<i64>;

    /// Clones a project into a folder of its own and adds it. A project that is here already, by
    /// its link or remote, is returned as it is.
    async fn install_project(&self, install: &ProjectInstall) -> Result<Project>;

    /// Where a base branch is, as a commit.
    async fn branch_tip(&self, project_id: &str, branch: &str) -> Result<String>;

    /// [`Self::branch_tip`] after fetching it, when it is `origin/<name>`, with this machine's
    /// credentials (best effort: offline, the tip it has). For a sandbox, which has none.
    async fn fetch_branch_tip(&self, project_id: &str, branch: &str) -> Result<String>;

    /// [`Self::bundle_project`] of one base branch, without what `have` reaches.
    async fn bundle_branch(
        &self,
        project_id: &str,
        branch: &str,
        have: &[String],
    ) -> Result<SavePart>;

    /// Has a base branch be at `tip` in this machine's own copy of a project, which nobody works
    /// in. Answers the commits a bundle may leave out while that commit is missing, and nothing
    /// once it is done. With no branch, only has the commit here.
    async fn put_branch(
        &self,
        project_id: &str,
        branch: &str,
        tip: &str,
        bundle: &Option<SavePart>,
    ) -> Result<Vec<String>>;

    /// Ends an install, and removes what it put here.
    async fn cancel_project_install(&self, token: &str) -> Result<()>;

    /// The files git ignores in the checkout that the project copies into new workspaces, without
    /// large ones. For another machine that has the project and lacks them.
    async fn list_copied_files(&self, project_id: &str) -> Result<Vec<String>>;

    /// Those of `paths` that this machine's project would copy too, and does not have.
    async fn missing_copied_files(&self, project_id: &str, paths: &[String])
    -> Result<Vec<String>>;

    /// One of [`Self::list_copied_files`], in base64.
    async fn read_copied_file(&self, project_id: &str, path: &str) -> Result<String>;

    /// Puts one of [`Self::missing_copied_files`] into the checkout.
    async fn put_copied_file(&self, project_id: &str, path: &str, data: &str) -> Result<()>;

    /// Copies the project's files into a workspace that was made without them.
    async fn copy_files_into(&self, workspace_id: &str) -> Result<()>;

    /// AddProject persists a new project and returns the saved copy (PRD §15.1). A
    /// stable slug id is derived from the name (or repo path) and de-duplicated; the
    /// avatar letter and a color are assigned if the caller left them empty.
    /// New projects default to expanded in the sidebar tree (Open=true).
    /// Empty BaseBranch is filled via SuggestBaseBranch (origin/main → main → …).
    async fn add_project(&self, p: &Project) -> Result<Project>;

    /// AddProjectGroup creates a sidebar project group. A UUID is assigned when id is
    /// empty; new groups default to Open=true.
    async fn add_project_group(&self, g: &ProjectGroup) -> Result<ProjectGroup>;

    /// Clones a repository into a new folder of `parent` on this machine and returns its path.
    async fn clone_repository(&self, url: &str, parent: &str) -> Result<String>;

    /// DeleteProject removes a project and everything under it (loops, PRs, inbox rows),
    /// stopping any running loops first. The UI re-fetches its lists afterward.
    async fn delete_project(&self, id: &str) -> Result<()>;

    /// DeleteProjectGroup removes a group; its projects become ungrouped.
    async fn delete_project_group(&self, id: &str) -> Result<()>;

    /// DeleteScheduledPrompt keeps any workspaces already created by the schedule.
    async fn delete_scheduled_prompt(&self, id: &str) -> Result<()>;

    async fn get_project(&self, id: &str) -> Result<Project>;

    /// ImportConductor adopts every live Conductor workspace whose worktree
    /// still exists (in place, no setup), adding projects for unknown repos,
    /// and copies each visible session into a chat tab whose first send
    /// carries the transcript. Worktrees already in Recur are skipped, so a
    /// rerun imports nothing twice. No Conductor database: an empty report.
    async fn import_conductor(&self) -> Result<crate::api::ConductorImport>;

    /// ListBranches returns base-branch picker choices for a project repo: remote-
    /// tracking refs first (one group per remote name), then local heads under
    /// "Local". Within each group tips are newest-first; the project's configured
    /// BaseBranch is promoted to the front of its group when present. An empty /
    /// unborn repo returns the intended base branch as a Local choice:
    /// StartWorkspace will create an empty initial commit on it.
    async fn list_branches(&self, project_id: &str) -> Result<Vec<BranchChoice>>;

    /// ListBranchesForPath is ListBranches for an unsaved new-project form: the
    /// picker needs remotes/locals before a project id exists. preferred is only
    /// used to promote an already-existing tip; it is never injected as a phantom
    /// choice (empty/stale preferred must not invent "main" or a prior repo's base).
    async fn list_branches_for_path(
        &self,
        repo_path: &str,
        preferred: &str,
    ) -> Result<Vec<BranchChoice>>;

    /// The folders in `path` on this machine (the home folder when empty). Hidden ones only with
    /// `hidden`; links to folders are followed.
    async fn list_directories(&self, path: &str, hidden: bool) -> Result<DirListing>;

    async fn list_project_groups(&self) -> Result<Vec<ProjectGroup>>;

    async fn list_projects(&self) -> Result<Vec<Project>>;

    /// ListScheduledPrompts lists schedules and their latest outcomes. An empty
    /// projectID returns schedules across all projects.
    async fn list_scheduled_prompts(&self, project_id: &str) -> Result<Vec<ScheduledPrompt>>;

    /// PauseScheduledPrompt changes whether future occurrences may launch.
    async fn pause_scheduled_prompt(&self, id: &str, paused: bool) -> Result<()>;

    /// PreviewCopyFiles lists files in the project's checkout that match the given
    /// glob patterns (same syntax as Project.CopyFiles). Used by project settings
    /// to preview what will be copied into new workspaces.
    async fn preview_copy_files(
        &self,
        project_id: &str,
        patterns: &str,
    ) -> Result<CopyFilesPreview>;

    /// PreviewScheduledPrompt validates timing and returns the next three run times.
    async fn preview_scheduled_prompt(&self, p: &ScheduledPrompt) -> Result<Vec<i64>>;

    /// ReorderProjectGroups persists a new sidebar group order.
    async fn reorder_project_groups(&self, ids: &[String]) -> Result<()>;

    /// ReorderProjects persists a new sidebar project order. ids must be a complete
    /// permutation of the current project ids.
    async fn reorder_projects(&self, ids: &[String]) -> Result<()>;

    /// RunScheduledPromptNow returns the workspace while setup proceeds in the background.
    async fn run_scheduled_prompt_now(&self, id: &str) -> Result<String>;

    /// SaveScheduledPrompt accepts only models offered by the existing model picker.
    async fn save_scheduled_prompt(&self, p: &ScheduledPrompt) -> Result<ScheduledPrompt>;

    /// SetProjectGroup assigns a project to a group (empty groupID = ungrouped).
    async fn set_project_group(&self, project_id: &str, group_id: &str) -> Result<Project>;

    /// SuggestBaseBranch returns the preferred default base for a repo path (used by
    /// the new-project form before the project exists). Non-git paths return "main".
    async fn suggest_base_branch(&self, repo_path: &str) -> Result<String>;

    /// UpdateProjectGroup persists name/open edits for an existing group.
    async fn update_project_group(&self, g: &ProjectGroup) -> Result<ProjectGroup>;

    /// UpdateProjectRunConfig persists edits to an existing project (PRD §15.1, §18).
    async fn update_project_run_config(&self, p: &Project) -> Result<Project>;
}
