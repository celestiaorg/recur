//! `SavesService`: saves, moves and copies of workspaces over the engine.

use std::time::Duration;

use async_trait::async_trait;
use recur_domain::{
    Activity, Place, SaveHave, SaveImport, SaveManifest, SaveMark, Workspace, WorkspaceRelease,
};

use super::rt::rt;
use super::{AppServices, err};
use crate::Result;
use crate::api::SavesService;

const MAX_WAIT: i64 = 60_000;
const MAX_HOLD: i64 = 600_000;

fn millis(ms: i64, max: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms.clamp(0, max)).unwrap_or(0))
}

impl AppServices {
    /// Services to read a save with ([`recur_engine::saves::store::SaveStore::lay_out`]): nothing
    /// is recovered, started or sent.
    pub async fn over_save(
        store: std::sync::Arc<recur_store::Store>,
        root: &std::path::Path,
    ) -> std::sync::Arc<Self> {
        let config = super::AppConfig::under(&root.join("data"));
        let opts = super::AppOptions {
            pin: Some(None),
            forges: Some(Vec::new()),
            trackers: Some(Vec::new()),
            git: Some(recur_engine::GitSetup {
                worktree_root: root.to_string_lossy().into_owned(),
                warning_title: String::new(),
                warning: String::new(),
            }),
            acp_agents: Some(&[]),
        };
        Self::new(store, config, opts).await
    }

    /// What belongs to this machine ends here: terminals, language servers, editor state.
    fn close_workspace_processes(&self, id: &str) {
        self.editor.forget(id);
        self.term_persist.forget(id);
        let (term, id2) = (self.term.clone(), id.to_owned());
        std::thread::spawn(move || term.close_background(&id2));
        self.lsp.close_workspace(id);
        self.index.drop_index(id);
    }
}

#[async_trait]
impl SavesService for AppServices {
    async fn activity(&self) -> Result<Activity> {
        rt!(self, => |s| Ok(s.engine.activity()))
    }

    async fn list_save_marks(&self) -> Result<Vec<SaveMark>> {
        rt!(self, => |s| Ok(s.engine.list_save_marks()))
    }

    async fn take_save(&self, workspace_id: &str, have: &SaveHave) -> Result<SaveManifest> {
        rt!(self, workspace_id, have => |s| {
            s.engine.take_save(&workspace_id, &have).await.map_err(err)
        })
    }

    async fn read_save_part(
        &self,
        workspace_id: &str,
        sha256: &str,
        offset: i64,
    ) -> Result<String> {
        rt!(self, workspace_id, sha256, offset => |s| {
            s.engine.read_save_part(&workspace_id, &sha256, offset).await.map_err(err)
        })
    }

    async fn quiesce(
        &self,
        workspace_id: &str,
        stop: bool,
        wait_ms: i64,
        hold_ms: i64,
    ) -> Result<()> {
        rt!(self, workspace_id, stop, wait_ms, hold_ms => |s| {
            let (wait, hold) = (millis(wait_ms, MAX_WAIT), millis(hold_ms, MAX_HOLD));
            s.engine
                .quiesce_workspace(&workspace_id, stop, wait, hold)
                .await
                .map_err(err)
        })
    }

    async fn unquiesce(&self, workspace_id: &str) -> Result<()> {
        rt!(self, workspace_id => |s| {
            s.engine.unquiesce_workspace(&workspace_id).await;
            Ok(())
        })
    }

    async fn release(
        &self,
        workspace_id: &str,
        to: &Place,
        generation: i64,
        digest: &str,
    ) -> Result<WorkspaceRelease> {
        rt!(self, workspace_id, to, generation, digest => |s| {
            let r = s
                .engine
                .release_workspace(&workspace_id, &to, generation, &digest)
                .await
                .map_err(err)?;
            s.close_workspace_processes(&workspace_id);
            Ok(r)
        })
    }

    async fn begin_import(&self, project_id: &str, manifest: &SaveManifest) -> Result<SaveImport> {
        rt!(self, project_id, manifest => |s| {
            s.engine.begin_import(&project_id, &manifest).await.map_err(err)
        })
    }

    async fn put_save_part(
        &self,
        workspace_id: &str,
        sha256: &str,
        offset: i64,
        data: &str,
    ) -> Result<i64> {
        rt!(self, workspace_id, sha256, offset, data => |s| {
            s.engine.put_save_part(&workspace_id, &sha256, offset, &data).await.map_err(err)
        })
    }

    async fn prepare_import(&self, workspace_id: &str) -> Result<SaveImport> {
        rt!(self, workspace_id => |s| s.engine.prepare_import(&workspace_id).await.map_err(err))
    }

    async fn activate(&self, release: &WorkspaceRelease) -> Result<Workspace> {
        rt!(self, release => |s| {
            s.editor.forget(&release.workspace_id);
            s.engine.activate_workspace(&release).await.map_err(err)
        })
    }

    async fn drop_import(&self, workspace_id: &str) -> Result<()> {
        rt!(self, workspace_id => |s| s.engine.drop_import(&workspace_id).await.map_err(err))
    }

    async fn list_imports(&self) -> Result<Vec<SaveImport>> {
        rt!(self, => |s| s.engine.list_imports().await.map_err(err))
    }

    async fn supersede(&self, workspace_id: &str, to: &Place, generation: i64) -> Result<bool> {
        rt!(self, workspace_id, to, generation => |s| {
            let lost = s
                .engine
                .supersede_workspace(&workspace_id, &to, generation)
                .await
                .map_err(err)?;
            if lost {
                s.close_workspace_processes(&workspace_id);
            }
            Ok(lost)
        })
    }

    async fn discard_copy(
        &self,
        workspace_id: &str,
        generation: i64,
        keep: bool,
        force: bool,
    ) -> Result<Option<Workspace>> {
        rt!(self, workspace_id, generation, keep, force => |s| {
            s.engine
                .discard_copy(&workspace_id, generation, keep, force)
                .await
                .map_err(err)
        })
    }

    async fn make_permanent(&self, workspace_id: &str) -> Result<Workspace> {
        rt!(self, workspace_id => |s| {
            s.engine.make_workspace_permanent(&workspace_id).await.map_err(err)
        })
    }
}
