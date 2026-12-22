//! Saves and single ownership of workspaces (`docs/places.md`), for a Manager.

use async_trait::async_trait;
use recur_domain::{
    Activity, Place, SaveHave, SaveImport, SaveManifest, SaveMark, Workspace, WorkspaceRelease,
};

use crate::Result;

/// Saving a workspace, and moving one: at the source [`quiesce`], [`take_save`] and [`release`];
/// at the destination [`begin_import`], [`put_save_part`], [`prepare_import`] and [`activate`].
/// Every call may be repeated; it answers the same or says what is different now.
///
/// [`quiesce`]: SavesService::quiesce
/// [`take_save`]: SavesService::take_save
/// [`release`]: SavesService::release
/// [`begin_import`]: SavesService::begin_import
/// [`put_save_part`]: SavesService::put_save_part
/// [`prepare_import`]: SavesService::prepare_import
/// [`activate`]: SavesService::activate
#[async_trait]
pub trait SavesService: Send + Sync {
    /// Every workspace a save can be taken of, and how far each has come. `save.due` events say
    /// the same as it happens; this is for what was missed.
    async fn list_save_marks(&self) -> Result<Vec<SaveMark>>;

    /// Takes a save of a workspace as it is, without holding it up. Parts and commits the caller
    /// has are only named. The rest waits to be read until the take after next.
    async fn take_save(&self, workspace_id: &str, have: &SaveHave) -> Result<SaveManifest>;

    /// A piece of a part of a take, in base64. Empty past its end.
    async fn read_save_part(&self, workspace_id: &str, sha256: &str, offset: i64)
    -> Result<String>;

    /// Refuses new turns and changes, and waits at most `wait_ms` for what runs, which `stop`
    /// stops; the error [`HOLD_WAITS`] says that it has not ended. The hold ends by itself
    /// `hold_ms` later; asking again extends it.
    ///
    /// [`HOLD_WAITS`]: recur_domain::HOLD_WAITS
    async fn quiesce(
        &self,
        workspace_id: &str,
        stop: bool,
        wait_ms: i64,
        hold_ms: i64,
    ) -> Result<()>;

    /// Ends a hold.
    async fn unquiesce(&self, workspace_id: &str) -> Result<()>;

    /// Durably gives a quiesced workspace to another machine, if it is still what the save with
    /// `digest` says and everything in it can be carried. This copy is read-only from then on.
    async fn release(
        &self,
        workspace_id: &str,
        to: &Place,
        generation: i64,
        digest: &str,
    ) -> Result<WorkspaceRelease>;

    /// Starts an import into a project here, or goes on with a newer save of the same workspace.
    /// Answers which parts to send, and the commits a bundle may leave out.
    async fn begin_import(&self, project_id: &str, manifest: &SaveManifest) -> Result<SaveImport>;

    /// Adds a piece of a part, in base64, and answers how much of it is here.
    async fn put_save_part(
        &self,
        workspace_id: &str,
        sha256: &str,
        offset: i64,
        data: &str,
    ) -> Result<i64>;

    /// Puts the imported code and files in place, hidden, and the first time sets the project up.
    async fn prepare_import(&self, workspace_id: &str) -> Result<SaveImport>;

    /// Makes a prepared import this machine's workspace.
    async fn activate(&self, release: &WorkspaceRelease) -> Result<Workspace>;

    /// Gives up an import and undoes what it put here.
    async fn drop_import(&self, workspace_id: &str) -> Result<()>;

    /// The imports under way.
    async fn list_imports(&self) -> Result<Vec<SaveImport>>;

    /// Says that the workspace was recovered elsewhere at `generation`. Stops what runs here and
    /// makes this copy read-only. False when this machine's claim is newer.
    async fn supersede(&self, workspace_id: &str, to: &Place, generation: i64) -> Result<bool>;

    /// Removes the copy of a workspace another machine owns, if it is still what was released or
    /// `force` says so. With `keep` the copy becomes a workspace of its own, which is returned.
    async fn discard_copy(
        &self,
        workspace_id: &str,
        generation: i64,
        keep: bool,
        force: bool,
    ) -> Result<Option<Workspace>>;

    /// What this machine does now, for whoever may let it stop.
    async fn activity(&self) -> Result<Activity>;

    /// Gives an idle workspace an id no other machine mints, announced as a hoist.
    async fn make_permanent(&self, workspace_id: &str) -> Result<Workspace>;
}
