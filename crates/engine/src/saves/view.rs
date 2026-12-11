//! A save as a database and a worktree of their own, to be read and never worked in.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use recur_domain::{Project, SavePart};
use recur_store::{ImportTarget, Store};

use super::import::{code_state, put_files, read_rows};
use super::store::{SaveStore, Saved};
use super::take::{Tokens, io_err, private_dir};
use crate::core::{EngineError, Result};

impl SaveStore {
    /// Where views are. Nothing in it outlives the process that made it.
    pub fn views(&self) -> std::path::PathBuf {
        self.dir.join("views")
    }

    /// Lays a save out below `root`, which is new: a data dir with its rows and files, and its
    /// code in `<root>/worktree`. The project has the id it has where the save is from.
    pub async fn lay_out(
        &self,
        saved: &Saved,
        project: &Project,
        root: &Path,
    ) -> Result<Arc<Store>> {
        let m = &saved.manifest;
        let data = root.join("data");
        private_dir(&data).map_err(io_err)?;
        let code = code_state(&m.code)?;
        // Objects are the kept repository's; branches and worktrees are this one's.
        let repo = root.join("repo.git");
        recur_git::init_bare(&repo, &m.code.object_format)
            .await
            .map_err(io_err)?;
        let objects = self.repo(&saved.repo).join("objects");
        let info = repo.join("objects/info");
        std::fs::create_dir_all(&info).map_err(io_err)?;
        std::fs::write(info.join("alternates"), format!("{}\n", objects.display()))
            .map_err(io_err)?;
        // What is read later uses the user's configuration: no filter or diff command of it, and
        // the line endings the files were written with.
        std::fs::create_dir_all(repo.join("info")).map_err(io_err)?;
        std::fs::write(repo.join("info/attributes"), "* !filter !diff !merge\n").map_err(io_err)?;
        let plain = ["config", "core.autocrlf", "false"];
        let at = repo.to_string_lossy().into_owned();
        let set = recur_git::command(["-C", &at]).args(plain).output().await;
        set.map_err(io_err)?;
        let (repo, worktree) = (
            repo.to_string_lossy().into_owned(),
            root.join("worktree").to_string_lossy().into_owned(),
        );
        recur_git::restore_plain(recur_git::Restore {
            repo: &repo,
            worktree: &worktree,
            workspace_id: &m.workspace_id,
            base_branch: &m.code.base_branch,
            state: &code,
        })
        .await
        .map_err(|e| EngineError(format!("the code of the save cannot be read: {e}")))?;

        let parts: HashMap<String, SavePart> = m
            .parts
            .iter()
            .map(|p| (p.name.clone(), p.clone()))
            .collect();
        // By their hashes in one folder, as an import has them.
        let flat = root.join("parts");
        private_dir(&flat).map_err(io_err)?;
        for p in parts.values() {
            let link = flat.join(&p.sha256);
            if !link.exists() {
                std::fs::hard_link(self.part(&p.sha256), &link)
                    .or_else(|_| std::fs::copy(self.part(&p.sha256), &link).map(drop))
                    .map_err(io_err)?;
            }
        }
        let project = Project {
            repo_path: repo,
            base_branch: m.code.base_branch.clone(),
            is_git: true,
            ..project.clone()
        };
        let m = m.clone();
        tokio::task::spawn_blocking(move || -> Result<Arc<Store>> {
            let tokens = Tokens::new(&data, &worktree, &m.workspace_id, true);
            put_files(&data, &m, &flat, &tokens)?;
            let store =
                Store::open_without_secrets(&recur_store::paths::db_path(&data)).map_err(io_err)?;
            store.add_project(project.clone()).map_err(io_err)?;
            let target = ImportTarget {
                workspace_id: m.workspace_id.clone(),
                project_id: project.id,
                worktree_path: worktree,
                port: 0,
                generation: m.generation,
                digest: m.digest.clone(),
            };
            let names: Vec<String> = m.parts.iter().map(|p| p.name.clone()).collect();
            store
                .import_workspace(&target, &names, &|n| {
                    let part = parts
                        .get(n)
                        .ok_or_else(|| recur_store::Error::Msg(format!("no part {n:?}")))?;
                    read_rows(&flat, part)
                        .map(|t| tokens.back(&t))
                        .map_err(|e| recur_store::Error::Msg(e.0))
                })
                .map_err(io_err)?;
            Ok(Arc::new(store))
        })
        .await
        .map_err(io_err)?
    }
}
