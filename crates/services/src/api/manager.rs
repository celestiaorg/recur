//! What a Manager does for the clients that use it (`docs/places.md`). Desktops only, and only
//! those that see all its machines.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::{
    DockerContext, SandboxAction, SandboxCheck, SandboxLimits, SandboxProfile, SandboxProvider,
    SandboxSettings, SandboxSetup, SandboxStart,
};
use crate::{Error, Result};

/// A machine that lists a workspace another machine has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PlaceConflict {
    pub workspace_id: String,
    pub title: String,
    /// The machine that has it, by key; empty for the Manager's own.
    pub machine: String,
    /// The machine that lists it too.
    pub claimant: String,
}

/// The newest save of a workspace, or why there is none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SaveStatus {
    /// Unix ms; 0 when there is none.
    pub saved_at: i64,
    /// Where it is kept.
    pub keeper: String,
    /// The workspace has come further since.
    pub behind: bool,
    /// Why no newer one is taken.
    pub why: String,
    /// What the workspace had then that the save lacks, with why.
    pub left: Vec<String>,
}

/// What a Manager keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SavesOverview {
    /// On its disk.
    pub bytes: i64,
    /// The machines it takes none of, by key. Its own is not in here.
    pub off: Vec<String>,
    /// It takes them of itself too.
    pub own: bool,
    pub workspaces: Vec<KeptSaves>,
}

/// The saves of one workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct KeptSaves {
    pub workspace_id: String,
    pub title: String,
    /// The machine it was last saved from, by key.
    pub machine: String,
    pub saved_at: i64,
    pub saves: i64,
    /// Without its code.
    pub bytes: i64,
    /// No machine lists it any more.
    pub gone: bool,
}

/// A project on its way to a machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectSetup {
    pub machine: String,
    pub project_id: String,
    /// What happens now, for people.
    pub step: String,
    /// Why it stopped. Empty while it goes on.
    pub error: String,
    pub done: bool,
}

/// A workspace on its way to another machine (`docs/places.md`, Ownership and moving).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkspaceMove {
    pub workspace_id: String,
    pub title: String,
    /// The machine it leaves, by key; empty for this one.
    pub from: String,
    pub from_name: String,
    pub to: String,
    pub to_name: String,
    /// Its machine is lost, and its newest save goes on.
    pub recover: bool,
    pub step: MoveStep,
    /// What happens now, for people.
    pub now: String,
    /// What it waits for before it goes on.
    pub waits: String,
    /// Why it stopped.
    pub error: String,
    /// Files a person may have copied to where it arrived.
    pub files: Vec<String>,
    pub can_cancel: bool,
    /// Nothing but a save gets it on: a machine it needs does not answer.
    pub can_recover: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MoveStep {
    /// The workspace works as before.
    #[default]
    Preparing,
    /// It takes nothing new, and what runs may end.
    Turn,
    /// It is held: the last difference goes over.
    Handover,
    /// Its machine let go.
    Arriving,
    /// It is there, and lacks files that the project copies and git ignores.
    Arrived,
    /// The move is off, and the workspace is where it was.
    Failed,
}

impl WorkspaceMove {
    /// The workspace takes no changes at the moment.
    pub fn held(&self) -> bool {
        matches!(self.step, MoveStep::Handover | MoveStep::Arriving)
    }

    pub fn over(&self) -> bool {
        matches!(self.step, MoveStep::Failed | MoveStep::Arrived)
    }
}

/// What putting `recur-host` on a machine over ssh would change there, for a person to agree to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HostPlan {
    /// `install`, `update`, `start` or `pair`.
    pub action: String,
    /// The machine's own name for its system.
    pub system: String,
    /// What runs there after it, and before when that is another.
    pub version: String,
    pub from: String,
    /// Whose ssh reaches it.
    pub manager: String,
    /// Every change there, a sentence each.
    pub changes: Vec<String>,
    /// What to know that changes nothing.
    pub notes: Vec<String>,
    /// What is missing, and the command that brings it. Nothing is installed while it is here.
    pub blocked: String,
    /// Agents that work there now.
    pub working: i64,
}

/// A machine being installed, updated or uninstalled, and the last ones that failed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HostJob {
    /// Its ssh name, or its key.
    pub id: String,
    /// What happens now, for people.
    pub step: String,
    pub error: String,
    /// It stopped because agents work there.
    pub busy: bool,
    /// What it is here, once it is paired.
    pub machine: String,
    pub done: bool,
}

fn none<T>() -> Result<T> {
    Err(Error::new("this machine manages no others"))
}

#[async_trait]
pub trait ManagerService: Send + Sync {
    /// Pairs with the machine at `target` and returns its key.
    async fn add_machine(&self, target: &str, code: &str) -> Result<String> {
        let _ = (target, code);
        none()
    }

    /// Looks at a machine over ssh (`[user@]host[:port]`, or a key for one that is here) and
    /// changes nothing. An error is ssh's own words, and after an empty line what to do.
    async fn plan_host(&self, id: &str) -> Result<HostPlan> {
        let _ = id;
        none()
    }

    /// Does what the person agreed to: `changes` as [`ManagerService::plan_host`] said. With
    /// `force` also while agents work there. Returns at once; [`ManagerService::host_jobs`] says
    /// how it goes.
    async fn install_host(&self, id: &str, changes: &[String], force: bool) -> Result<()> {
        let _ = (id, changes, force);
        none()
    }

    /// What taking the host off a machine would change; with `erase` its data and worktrees too.
    async fn plan_uninstall(&self, machine: &str, erase: bool) -> Result<HostPlan> {
        let _ = (machine, erase);
        none()
    }

    async fn uninstall_host(&self, machine: &str, erase: bool, force: bool) -> Result<()> {
        let _ = (machine, erase, force);
        none()
    }

    async fn host_jobs(&self) -> Result<Vec<HostJob>> {
        Ok(Vec::new())
    }

    /// Stops a job, or puts one away that is over. What it began there may still finish.
    async fn cancel_host_job(&self, id: &str) -> Result<()> {
        let _ = id;
        Ok(())
    }

    async fn rename_machine(&self, machine: &str, name: &str) -> Result<()> {
        let _ = (machine, name);
        none()
    }

    async fn forget_machine(&self, machine: &str) -> Result<()> {
        let _ = machine;
        none()
    }

    /// Connects now instead of at the end of the backoff.
    async fn retry_machine(&self, machine: &str) -> Result<()> {
        let _ = machine;
        none()
    }

    /// Workspaces that more than one machine lists.
    async fn list_conflicts(&self) -> Result<Vec<PlaceConflict>> {
        Ok(Vec::new())
    }

    /// A human's choice: the workspace is the one `machine` has.
    async fn resolve_conflict(&self, workspace_id: &str, machine: &str) -> Result<()> {
        let _ = (workspace_id, machine);
        none()
    }

    async fn save_status(&self, workspace_id: &str) -> Result<SaveStatus> {
        let _ = workspace_id;
        none()
    }

    async fn saves_overview(&self) -> Result<SavesOverview> {
        none()
    }

    /// Takes saves of a machine, or does not. An empty key is the Manager's own.
    async fn set_saving(&self, machine: &str, on: bool) -> Result<()> {
        let _ = (machine, on);
        none()
    }

    /// Deletes a workspace's saves. The newest of one that a machine still has is taken again.
    async fn delete_saves(&self, workspace_id: &str) -> Result<()> {
        let _ = workspace_id;
        none()
    }

    /// Has `machine` (empty for the Manager's own) get a project that is on another, and returns
    /// what it is called there. A second call waits for the first.
    async fn ensure_project(&self, machine: &str, project_id: &str) -> Result<String> {
        let _ = (machine, project_id);
        none()
    }

    /// The projects being set up, and the ones that failed until they are tried again.
    async fn list_project_setups(&self) -> Result<Vec<ProjectSetup>> {
        Ok(Vec::new())
    }

    async fn cancel_project_setup(&self, machine: &str, project_id: &str) -> Result<()> {
        let _ = (machine, project_id);
        Ok(())
    }

    /// Moves a workspace to `machine` (its key; empty for the Manager's own) once its turn is
    /// over, or at once with `stop`. Returns its id, which a move may make permanent first.
    async fn move_workspace(
        &self,
        workspace_id: &str,
        machine: &str,
        stop: bool,
    ) -> Result<String> {
        let _ = (workspace_id, machine, stop);
        none()
    }

    /// Calls a move off while its machine still has the workspace, and puts a failed one away.
    async fn cancel_move(&self, workspace_id: &str) -> Result<()> {
        let _ = workspace_id;
        none()
    }

    /// Goes on from the newest save at `machine` with a workspace whose machine is away. That
    /// machine's copy becomes read-only when it is back.
    async fn recover_workspace(&self, workspace_id: &str, machine: &str) -> Result<()> {
        let _ = (workspace_id, machine);
        none()
    }

    /// Has the machine a workspace moved to get the files its move says it lacks.
    async fn copy_missing_files(&self, workspace_id: &str) -> Result<()> {
        let _ = workspace_id;
        none()
    }

    async fn list_moves(&self) -> Result<Vec<WorkspaceMove>> {
        Ok(Vec::new())
    }

    /// What Settings shows about sandboxes.
    async fn sandbox_settings(&self) -> Result<SandboxSettings> {
        none()
    }

    /// Adds or changes a provider. An empty `key` keeps the stored one.
    async fn save_sandbox_provider(&self, provider: &SandboxProvider, key: &str) -> Result<String> {
        let _ = (provider, key);
        none()
    }

    /// Forgets a provider that has no sandboxes.
    async fn delete_sandbox_provider(&self, id: &str) -> Result<()> {
        let _ = id;
        none()
    }

    /// Asks a provider who the key is and what it allows.
    async fn check_sandbox_provider(&self, id: &str) -> Result<SandboxCheck> {
        let _ = id;
        none()
    }

    /// Checks a provider that is not saved yet, as [`ManagerService::check_sandbox_provider`]
    /// does a saved one. Nothing is stored or made.
    async fn probe_sandbox_provider(&self, provider: &SandboxProvider) -> Result<SandboxCheck> {
        let _ = provider;
        none()
    }

    /// The Docker contexts of the Manager's user, to pick one from. Nothing is changed.
    async fn docker_contexts(&self) -> Result<Vec<DockerContext>> {
        none()
    }

    /// Runs what the driver assumes against the person's own account, cleans up, and tells what
    /// differs in [`SandboxSettings::live`].
    async fn try_sandbox_provider(&self, id: &str) -> Result<()> {
        let _ = id;
        none()
    }

    /// Adds or changes a profile.
    async fn save_sandbox_profile(&self, profile: &SandboxProfile) -> Result<String> {
        let _ = profile;
        none()
    }

    async fn delete_sandbox_profile(&self, id: &str) -> Result<()> {
        let _ = id;
        none()
    }

    async fn set_sandbox_limits(&self, limits: &SandboxLimits) -> Result<()> {
        let _ = limits;
        none()
    }

    /// Has a project start ready at a provider: a snapshot of a sandbox with its code and
    /// setup, made again when its base moves. It is kept, and may cost, at the provider.
    async fn prepare_sandbox(&self, provider: &str, project_id: &str) -> Result<()> {
        let _ = (provider, project_id);
        none()
    }

    async fn delete_prepared_sandbox(&self, provider: &str, project_id: &str) -> Result<()> {
        let _ = (provider, project_id);
        none()
    }

    /// Looks at a server over ssh (`[user@]host[:port]`) for Incus and changes nothing.
    async fn plan_incus(&self, host: &str) -> Result<SandboxSetup> {
        let _ = host;
        none()
    }

    /// Runs `commands` as root there, as [`ManagerService::plan_incus`] said and only when sudo
    /// asks no password, and looks again.
    async fn set_up_incus(&self, host: &str, commands: &[String]) -> Result<SandboxSetup> {
        let _ = (host, commands);
        none()
    }

    /// Looks for Firecrab on a Linux server over ssh, or with an empty `host` on the Manager's
    /// own machine, and changes nothing.
    async fn plan_firecrab(&self, host: &str) -> Result<SandboxSetup> {
        let _ = host;
        none()
    }

    /// Runs `commands` there as [`ManagerService::plan_firecrab`] said, when nothing asks a
    /// password, and looks again.
    async fn set_up_firecrab(&self, host: &str, commands: &[String]) -> Result<SandboxSetup> {
        let _ = (host, commands);
        none()
    }

    /// Removes what Recur made on a provider's Incus server; with `boxes` its sandboxes too.
    /// Returns what went, and Incus itself stays.
    async fn remove_incus(&self, provider: &str, boxes: bool) -> Result<Vec<String>> {
        let _ = (provider, boxes);
        none()
    }

    /// Deletes a box of this Manager that it has no record of.
    async fn delete_sandbox_orphan(&self, provider: &str, name: &str) -> Result<()> {
        let _ = (provider, name);
        none()
    }

    /// Starts a sandbox and returns the id of its workspace once that is on record.
    async fn start_sandbox(&self, start: &SandboxStart) -> Result<String> {
        let _ = start;
        none()
    }

    async fn sandbox_action(&self, workspace_id: &str, action: SandboxAction) -> Result<()> {
        let _ = (workspace_id, action);
        none()
    }
}
